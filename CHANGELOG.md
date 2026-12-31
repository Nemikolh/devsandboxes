# Changelog

## Unreleased

### Added

- **Sandboxes under gVisor.** `isolation = "gvisor"` on a sandbox or template runs its container under [gVisor](https://gvisor.dev), a kernel of its own in userspace instead of the host's, for code you trust less than your own. On docker and rootless podman, on Linux: `devsandbox install gvisor` downloads a pinned gVisor, checks it and registers it (`--runtime docker|podman` picks the engine, `--remove` undoes it). Docker needs `sudo`, for a script it shows first; podman needs no root. A host that can't give it refuses the `run` and says why, never running with less, and `privileged`, a feature's included, is refused with it. Services are reached by name as usual. Image builds, feature installs and the sandbox's services stay on the engine's ordinary runtime, outside gVisor.

  ```toml
  [sandbox.untrusted]
  folder = "../some-repo"
  image = "node:22"
  isolation = "gvisor"
  ```

- **A sandbox can run without a container.** `isolation = "none"` on a sandbox runs its instances straight on your host, as your user, for work a container can't do: Xcode, a GPU through Metal, KVM. Everything it runs, lifecycle commands included, is inside the OS's own sandbox: bubblewrap on Linux, Seatbelt on macOS. It can write its folder, its git dir, a temp dir and package caches of its own, so cargo, npm, pnpm, Yarn, Bun, Deno, Go, pip and uv install with no configuration, and can't reach your logins, ssh keys and agent, container engines or other processes. **This is weaker than a container**: most of your files stay readable, the network is open, and on macOS what runs in the iOS simulator is outside it. Linux needs bubblewrap, which `devsandbox install deps` sets up; a host without it refuses. `os-sandbox-write` names more paths it may write, such as Xcode's `DerivedData`, and `os-sandbox = false`, on the sandbox itself, turns it off. Each instance still gets its own worktree and branch, its lifecycle commands, `containerEnv` and `remoteEnv`, and a row whose status reads `host`. `port-env = { PORT = 3000 }` gives each one a port of its own in that variable, 3000 or the next free one, the same until `rm`, so parallel dev servers don't collide. Its `services` run in containers, and `DB_PORT = "db:5432"` there gives each instance the port of its own database, published on 127.0.0.1 only. `exec` runs in its folder, in a session you can leave and get back to with `--attach` when it has a terminal. `ps` and the dashboard count what still runs there, and `stop` and `rm` end it, background processes included. No container runtime is needed, unless it has services. The sandbox must say it itself, not a template, and can't set anything that needs a container, such as `image` or `mounts`. Only you can start one, from that host's command line or dashboard: a dispatcher, the fleet, the web page and other clients of the API are refused. **Terminals there from another machine or a paired browser are off until you turn them on for it, on that host**: `devsandbox machine set NAME --host-terminals on` or `devsandbox web set DEVICE --host-terminals on` gives it a shell on that host as you, inside the OS's sandbox, never in an instance with `os-sandbox = false`. Turning it off hangs up what it has open; the sessions go on. After `devsandbox login`, its `exec` and dashboard terminals log in git and `gh`, for the sandbox's own GitHub repos, Claude Code and Codex, writing nothing in your home; your own logins are only used with `os-sandbox = false`. On macOS, `gh` has to be built with Go 1.27 or later. Codex, `gh` and Claude Code have config dirs of the instance's own there, without your settings. Not on Windows yet.

  ```toml
  [sandbox.ios]
  folder = "../my-app"
  isolation = "none"
  ```

- **devsandbox installs what your sandboxes need.** `devsandbox install deps` looks at the sandboxes of your config and sets up what this host lacks: gVisor on the runtime each one uses, and on Linux bubblewrap, by apt, dnf or pacman, with the AppArmor profile Ubuntu 24.04 needs. It lists what is missing and shows any script it runs with `sudo` before it asks. In a terminal, `run`, `start`, `rebuild` and `exec` offer it when something is missing, then go on; the dashboard asks in a modal. Without a terminal, or for another machine, they are refused naming the command. API clients get a `missing-deps` error listing what is missing, and a detached `start` now answers once its checks passed.

- **A sandbox can pick its container runtime.** `runtime = "docker"`, `"podman"` or `"apple"` on a sandbox or template creates its instances there, whatever the host's default or `DEVSANDBOX_RUNTIME` says. A host where that runtime isn't installed or doesn't answer refuses the `run` before making anything, and `run --place` only picks a machine that has it. Changing the key is drift, and `devsandbox rebuild` moves the instance: its container and its own services are removed from the old runtime, then made on the new one, where the services start empty. It asks in a terminal before deleting those services' data, and is refused without one. An instance with named volumes of its own isn't moved, as they can't follow, nor is one whose service needs a fixed host port that a container staying behind holds. In a host's capacity report, `runtimes` lists what is installed, in place of `runtime`.

### Fixed

- An instance created or rebuilt from this version on stays on the runtime it was created on: changing `DEVSANDBOX_RUNTIME`, or installing docker on a Mac that used Apple's `container`, no longer makes `exec`, `start`, `stop`, `logs`, `rebuild` or `rm` treat it as gone. `ps`, the dashboard and the daemon follow the containers of every runtime your instances are on: `ps` adds a RUNTIME column when there is more than one, and `ps --json` has a `runtimes` list in place of `runtime_name`, `runtime_version` and `no_runtime`, with each instance's `runtime`. A runtime that is down or hangs is named, and its instances keep their last known status, or read `unknown`, instead of `missing`. `rebuild` stops before touching the instance when its runtime doesn't answer.
- With instances on several container runtimes, `gc`, `service ls`, `service rebuild` and `update` cover each of them, not only the default. `gc` skips a runtime that doesn't answer, deleting nothing there, and exits with an error once the others are done. A `scope = "global"` service gets one container per runtime its instances are on, each with its own data, and a note says so when a second one is made. A fixed host port already published by a container of another runtime is refused, naming that container.
- `gc` stops, removing nothing, when it can't tell which services a live instance uses: the config doesn't load or is gone, or the instance's sandbox or one of its services is no longer in it. It used to remove those services while the instance ran. `service rebuild` stops there too.
- `gc` no longer removes the services of an instance when the runtime fails to say whether it is running, or when the instance was made before devsandbox recorded runtimes and runs on another than the default. `service rebuild` remakes those services too.
- `service rebuild` does one runtime at a time, so a failure on one leaves the others with their service. It refuses, before removing anything, a fixed host port that containers on two runtimes would publish.
- `rm` stops before removing anything when the instance's runtime doesn't answer, instead of forgetting the instance and leaving its container behind. `rm --force` still does that, with a warning. Uncommitted changes are reported first, as `--force` discards them too.
- On Linux, desktop popups still waiting for an answer come back when the session bus drops while another popup is being closed. They used to stay away until the next popup.
- On podman, a sandbox keeps finding its services by name when podman's DNS stops answering: `run`, `start` and `service rebuild` write their addresses into its `/etc/hosts`.

## 0.14.0

A web dashboard, run by the daemon, drives every sandbox from a browser or a phone, reached on this machine, your network or your tailnet as its own Tailscale device, with devices paired by a typed code. Linear's, Notion's, Sentry's, Cloudflare's, Intercom's, PayPal's, Stripe's and Atlassian's MCP servers work in every sandbox with the host's login, an agent's own MCP login included, and one credential can hold an account per profile. Permission requests, pairing requests and new claim versions are answered in the Inbox instead of modals, and a new Credentials tab shows what access exists.

### Added

- **A web dashboard, served by the devsandbox daemon.** A page in your browser lists every sandbox and instance of every config root with its live status and, for a running one, its CPU and memory use, and starts, stops or rebuilds an instance, showing the command's output as it runs (rebuild always recreates the container). On a running instance, Shell opens a terminal in it and zidane opens zidane's TUI there, each at its own address, so back, reload and bookmarks work. A menu in the header lists the open terminals by instance and starts another session; switching between them keeps each one connected, scrollback included. Closing a tab, or the page, leaves the session running in the container, and the tabs come back when you reload; an instance's card lists every session running there (other browsers' and the CLI's included) to open or end. On a phone, a key bar gives the keys its keyboard lacks (esc, tab, ctrl, arrows, page up and down), the terminal stays above the on-screen keyboard, and dragging or flicking scrolls as a mouse wheel would, zidane's TUI included.

  `devsandbox web start` turns it on and prints where to reach it, `devsandbox web stop` turns it off, `devsandbox web status` says where it is reached; it stays on across restarts (`[web]` in `daemon.config.toml`) and keeps the daemon running while it is on. It listens on port 7690 (`--port` to change it; the next free port above when that one is taken). `--reach` picks where it is reached, any combination of `local` (this machine only), `network` (plain HTTP on your LAN address) and `tailscale` (HTTPS on your tailnet, as its own device `devsandbox-<machine>`, with no Tailscale app needed: MagicDNS and HTTPS certificates on in the tailnet suffice). A reach left out opens nothing. Without `--reach` it uses the saved set, else `tailscale` alone once its node has logged in, else `local`. The node's one-time login link shows in `web start`, `web status` and the dashboard; a headless machine sets `tailscale-auth-key` under `[web]` instead. Under Tailscale's default policy every device on your tailnet reaches the node; narrowing it means replacing the default allow-all grant.

  A new browser shows a code you approve by typing it: in the dashboard's Inbox, where the pairing request appears (`1`, then the code), or with `devsandbox web approve <code>`. Paired devices stay paired across restarts, and are listed, renamed and revoked in the dashboard's Web UI tab or with `devsandbox web devices|rename|revoke`. The Web UI tab also starts and stops the server, picks its reaches, shows the address as a QR code for a phone (`c`), and opens an address on a click. On `network` it is plain HTTP: use it on a network you trust, since anyone who can watch the traffic can take a device's cookie and act as it, terminals included.

  ```bash
  devsandbox web start --reach tailscale,local
  devsandbox web approve 482913
  ```

- **Linear's, Notion's, Sentry's, Cloudflare's, Intercom's, PayPal's, Stripe's and Atlassian's MCP servers through the broker.** devsandbox now ships the `mcp:linear`, `mcp:notion`, `mcp:sentry`, `mcp:cloudflare`, `mcp:intercom`, `mcp:intercom-eu`, `mcp:paypal`, `mcp:stripe` and `mcp:atlassian` claims (Intercom's US and EU servers are separate logins, one kind each) and wires them itself, with no feature, in every sandbox `run` creates or rebuilds from this release on, unless the sandbox sets its own proxy or CA (or opts out, below); an existing instance gets them at its next `rebuild`. Log in once on the host, `devsandbox login mcp:linear`, `devsandbox login mcp:notion`, `devsandbox login mcp:sentry`, `devsandbox login mcp:cloudflare`, `devsandbox login mcp:intercom`, `devsandbox login mcp:intercom-eu`, `devsandbox login mcp:paypal`, `devsandbox login mcp:stripe` or `devsandbox login mcp:atlassian` (a browser login; Linear also takes a pasted personal API key, Cloudflare a pasted API token, Intercom a pasted access token, Stripe a pasted agent API key), and every agent in every sandbox the credential is granted to uses that server with the token kept on the host: its MCP config keeps the vendor's own URL (`https://mcp.linear.app/mcp`, `https://mcp.notion.com/mcp`, `https://mcp.sentry.dev/mcp` or its org- and project-scoped paths, `https://mcp.cloudflare.com/mcp`, `https://mcp.intercom.com/mcp`, `https://mcp.eu.intercom.com/mcp`, `https://mcp.paypal.com/mcp` or their legacy `/sse`, `https://mcp.stripe.com`, `https://mcp.atlassian.com/v2/mcp`) with no auth config, and a login made after `run` needs no rebuild. While the host login exists, it replaces a login an agent made in the sandbox earlier. An agent's own MCP login from a sandbox (zidane's, Claude Code's, `codex mcp login`'s) also works: confirm it on the host and it becomes the host's login for every sandbox the profile reaches, as Claude Code's own Anthropic login already does, with the token kept on the host and the agent handed a placeholder; an agent's logout leaves the host's login alone. Atlassian's is the exception: its login server serves every Atlassian app, so devsandbox leaves it alone, and only `devsandbox login mcp:atlassian` on the host puts its token there. `access."mcp:linear".enabled = false` (or `"mcp:notion"`, `"mcp:sentry"`, `"mcp:cloudflare"`, `"mcp:intercom"`, `"mcp:intercom-eu"`, `"mcp:paypal"`, `"mcp:stripe"`, `"mcp:atlassian"`) keeps a sandbox out.

  ```bash
  devsandbox login mcp:linear   # opens Linear's login in your browser
  ```

- **One credential, one account per profile.** A credential can now hold a secret per profile besides its shared one, so your work and personal Claude subscriptions live under one `anthropic` credential instead of two you name by hand. `devsandbox login anthropic --shared` logs in the shared secret, which reaches the profiles the credential's `profiles` lists (every profile unless you limit it) and that hold no secret of their own; `devsandbox login anthropic@personal` logs in the secret profile `personal` uses: its own (`anthropic@personal`, used there instead of the shared one) when other profiles share the credential, else, `personal` being the only profile here, the shared one. A plain `devsandbox login anthropic` asks which profile, "shared" among the choices, when several exist, and just logs in when there is one or none. A `/login` from a sandbox on a profile lands on that profile's secret by itself and doesn't replace an account another profile uses; a login from a sandbox without a profile replaces the shared secret. `devsandbox access ls` lists each credential's secrets, with what each one reaches and the instances using it, and `devsandbox access revoke anthropic@personal` drops profile `personal`'s secret (the shared one, if `personal` is the only profile using it), `--shared` the shared one; a plain `access revoke anthropic` on a credential with several secrets asks whether to drop one secret or all of them.

  ```bash
  devsandbox login anthropic --shared   # one account for every profile
  devsandbox login anthropic@personal         # personal's own; work keeps the shared one
  ```

- **A Credentials tab in the dashboard.** Tab `7` lists this host's credentials as `devsandbox access ls` does: each credential, expanded into its secrets (`shared`, `@<profile>`) with their token state and expiry, and under each the rules and kept answers that grant it, read as what they allow, for whom and for how long. `d` on a rule or kept answer revokes it, so what access exists, and taking it back, needs no CLI.

- **Approve a new claim version from the Inbox.** A feature's claim version your credential hasn't approved now shows as an Inbox thread with the review `devsandbox access approve` prints: `1` approves it, `2` drops it, so a run refused for it can be unblocked from the dashboard.

- **Drift says why.** A drifted instance now names its cause wherever drift shows (the warnings, `rebuild`, `ps --json`, the dashboard): config, build, or both, and on a build change which inputs moved, e.g. `build changed (dockerfile, ghcr.io/…/gh:1)`. A moved feature tag no longer reads as "config changed".

### Changed

- **Permission requests are answered in the Inbox, not in a modal.** A sandbox's permission request now arrives as an Inbox thread every client lists, answered there with its numbered buttons (`:access` jumps to the oldest one). Nothing opens by itself over what you are doing any more; the tab bar still counts what is waiting.

- **A missing instance name is asked for.** Every verb taking an instance asks which one from a list on a terminal (`exec` lists only running ones) and fails with a usage error off one; `run` asks the sandbox, then where to run it. Long lists filter as you type; the arrows move, and only lists of up to three choices have letter hotkeys, so a letter never means two things.

- **devsandbox asks whether a change to your checkout's git was yours.** When a sandbox changes something your own git would run or follow, devsandbox still sets it aside. It now asks you about it in plain words: after the command, on a terminal, and as an Inbox item the dashboard answers with `1` (keep it, I made this change) or `2` (leave it set aside). `devsandbox guard keep|dismiss <id>` stay for scripts. Switching a remote between https and ssh (`https://host/o/r.git` ↔ `git@host:o/r`) is no longer flagged at all. The host's fetch of `origin` now trusts what the guard trusts, so `devsandbox trust-origin` is gone: a changed origin is just another change you're asked about.

- **A sandbox's login no longer replaces an account other profiles use.** When a credential's shared secret is used by several profiles (the profiles of your instances, those placed on other machines from here included, those your config declares, and those the credential lists), a login from a sandbox on one of them now adds that profile's own secret (`anthropic@personal`) instead of replacing the shared one, so the other profiles keep their account. On a host with a single profile, a login still replaces the shared secret in place. The login request says which it does, and the first `run` or `rebuild` after the upgrade notes, once, each credential whose shared secret serves several of those profiles (or one profile and instances without a profile), explaining the new rule. `devsandbox login anthropic --shared` still replaces the shared secret. `devsandbox login --profile` and a `devsandbox login anthropic` with no terminal on a host with several profiles still work, with a warning naming the new spelling, and will be refused in a future release. Going back to an older devsandbox after a profile secret exists needs `devsandbox access revoke anthropic@personal` (for each one) first: older versions refuse a `credentials.toml` holding one.

### Fixed

- **An unapproved credential claim stops `run` and `rebuild` before the build.** A feature whose claim version your credential hasn't approved used to be refused, or asked about, only after the whole image built, often minutes later. The question or refusal now comes first, before `initializeCommand`, the services and the image.

- **Credentials after a stop and start.** Restarting a sandbox could leave its brokered credential files missing or out of date: zidane came up signed out of Anthropic, for example, while other sandboxes were fine. The sandbox's helper could start before devsandbox had written the instance's current credential setup, and then kept the old one. devsandbox now replaces it as soon as the setup changes, and the helper's own errors go to `/run/devsandbox/boot.log` instead of nowhere.

- **Reattaching to a session redraws the screen.** `exec --attach`, the dashboard and the web dashboard reattached to a shell to a blank screen until you typed: the redraw nudge gave the shell a new size and took it back at once, so a shell like zsh saw no change and didn't redraw. The size change is now held a moment. Sessions started before the upgrade keep the old behaviour until they end.

- **The npm package's `devsandbox` no longer launches itself forever when `DEVSANDBOX_BINARY` points at an npm wrapper** (its own, or `node_modules/.bin/devsandbox` from any install). Each copy started the next until the machine ran out of processes. It now stops at once and says to point the variable at the native binary, or to unset it.

- **Clearer permission and login popups.** The desktop popup for a sandbox's permission request or login is titled with who asks for what (`web-1 logs in anthropic`), with the details and "Answer it in devsandbox's Inbox" on their own lines. It no longer shows the request id and command, which a notification can't copy, or a `devsandbox:` title prefix the app name already shows.

### Internal

- **Smaller binary.** The embedded Tailscale sidecar is built with only the features the web dashboard uses: 5.6 MB instead of 7.3 MB, with no code for ssh, taildrop, serve or exit nodes.
- **Rust 1.100.1** is the pinned toolchain.

<details><summary>Commits</summary>

- ddcf3dd5 fix(ci): require the web page and sidecar off windows only, since '' is falsy in an expression and made the windows release build require them
- 10227db9 docs(status): list the notification actions idea with its explore plan
- abe096a6 docs(notify): explore answering permission requests from their popup with approve, deny and open inbox buttons
- d7b54521 fix(broker): title permission and login popups with who asks for what and put the details and the inbox hint on their own lines, dropping the request id and command a notification can't copy and the devsandbox: title prefix the app name already shows
- 716016a9 docs(changelog): notes for the next release
- e985c20a fix(access): list mcp credentials after the others, each group by name, so access ls and the credentials tab do not bury the hand-made credentials among the mcp ones
- 620b602a fix(tui): word credentials rules and kept answers as what they allow, for whom and how long, since "this instance" out of its permission request named nothing
- 9b83c339 fix(tui): name the credentials tab's first column, align its detail and colour it like the instances tab and access ls, so names, shared secrets and profiles read apart at a glance
- 1e39136c docs(inbox): close the inbox asks plan, now that the living docs describe host asks in the inbox and the credentials tab
- b1cf25a1 feat(tui): add a credentials tab showing each credential's secrets, rules and kept answers, with d revoking a request's rule or answer, so what access exists is visible without the cli
- b0722714 feat(access): mirror pending claim versions into inbox ask threads and approve or drop them from the dashboard, so a run refused for an unapproved claim can be unblocked without a terminal
- 98ebd748 feat(web): answer web pairing requests from their inbox threads, so the code modal opens only when the user asks for it
- 5b445bd3 feat(tui): answer permission requests from their inbox threads, so no modal opens by itself over what the user is doing
- cdceda89 feat(inbox): mirror permission requests into host ask threads, so every client lists them where the user already answers what needs them
- 9cccc867 docs(inbox): plan answering host asks in the inbox instead of modals, plus a credentials tab
- 02dd945a fix(tui): rename the devices tab to web ui
- 32a44c6e chore(devsbts): build the sidecar with only the tailscale features it uses, so every devsandbox binary embeds 5.6 MB instead of 7.3 MB and the node carries no code for ssh, taildrop, serve or exit nodes
- 9821c839 fix(site): spell the gh prompt's profile login as an example, since a copied prompt must hold no placeholder
- 55eade0d fix(credentials): keep a credential named in access.<kind>.credential within its profiles grant, so a login judged from the grant never replaces a secret other profiles took by naming it
- d117c038 docs(credentials): close the per-profile credentials plan, leaving only the bridges' removal planned
- e2ceecfe feat(credentials): keep single-profile hosts replacing their shared secret in place, judging "only this profile uses it" from every profile known on the host, and note once which credentials now get per-profile secrets
- 2eb41c4c feat(access): list and revoke each secret of a credential, so one profile's account can go without taking the others, while access ls --json keeps its fields
- 53c2c4ae feat(login): name a profile's secret as N@P, the shared one with --shared, and ask which when several profiles exist, keeping --profile and scripted logins working meanwhile
- 2fe29a10 feat(broker): store a sandbox's login on the secret only its profile uses, so a personal login never replaces the work token
- dff10ae5 feat(credentials): key secrets by credential and profile, so one credential can hold an account per profile without mixing their tokens, caches or marks
- 6e2d6491 docs(credentials): agree per-profile credentials, with --shared and profile picks
- 0c85139b feat(credentials): ship mcp:atlassian as a native claim with a host login only, since auth.atlassian.com serves every atlassian app and is never intercepted
- a4927e85 feat(credentials): ship mcp:stripe as a native claim whose login runs on access.stripe.com, so an agent's own stripe login is captured across the two hosts
- fa2bffad feat(credentials): ship mcp:paypal as a native claim, so agents use paypal's mcp server, streamable or legacy sse, with the host's login
- fcaeadda feat(credentials): ship mcp:intercom and mcp:intercom-eu as native claims, one per regional oauth server, so agents use intercom's mcp server with the host's login
- a43bc0d2 feat(credentials): ship mcp:cloudflare as a native claim, so agents use cloudflare's api mcp server with the host's oauth login or a pasted api token
- 70b23f76 feat(credentials): ship mcp:sentry as a native claim, so agents use sentry's hosted mcp server with the host's login on any org or project path
- 11e18444 docs(credentials): bridge existing users through the per-profile credentials change
- 013e10b0 docs(credentials): explore one credential name holding a secret per profile
- 47f7e2a7 docs(credentials): every agent's mcp use, captured login and logout pass live with the host's linear login, closing rollout steps 4 and 5
- d03749e1 docs(credentials): record how codex's mcp client meets the broker
- cddbed68 feat(credentials): accept an agent's client id metadata document in a captured mcp login, so codex mcp login is captured like a dynamically registered one
- 773b6232 feat(credentials): mcp:linear and mcp:notion capture an agent's own login as the host's, so logging in from zidane or claude code works like devsandbox login
- 5f3b7ecb feat(credentials): refuse an agent's mcp token revocation in the broker, so an agent's logout never revokes the host's shared login
- befc1094 feat(credentials): broker an agent's mcp code exchange with devsandbox's client and store it as the host's login, so an agent's own login becomes the credential every sandbox uses
- 48e86d07 feat(credentials): an agent's mcp authorize url gets devsandbox's own client registered from the host in place of its phantom one, so the vendor only ever sees devsandbox
- ccaa71e2 feat(credentials): the broker answers an agent's mcp client registration with a phantom client, so nothing the sandbox registers reaches the server
- 299d3d52 feat(credentials): a brokered login may name a client the broker registers per login, so an mcp server with no fixed client can broker an agent's own login
- 00cdc63a docs(credentials): plan capturing an agent's own mcp login on the host by swapping its client for devsandbox's, refusing its logout's revocation
- 262c74fd docs(credentials): mcp servers wait on the live per-agent check
- c5f7d72d test(credentials): a docker end-to-end run of the native mcp:linear claim, so a token-less mcp call from a featureless sandbox is shown to get the host's credential
- 5aff2bb8 docs(credentials): park reading the agents' own mcp stores, since the broker's record already catches every agent's old login
- b9c19697 feat(credentials): record which sandboxes had their own mcp login replaced and warn at run and start, since that token stays valid until revoked
- 0d99752c feat(credentials): ship mcp:linear and mcp:notion as native claims, so every agent in a sandbox uses the host's login with no mcp auth config
- 63379710 feat(credentials): run skips native claims where wiring would replace the sandbox's own proxy or ca, with access.<kind>.enabled to force or drop one
- b80d738b feat(credentials): run wires devsandbox's native built-in claims with no feature, so a later host login reaches every sandbox without a rebuild
- 0a25f357 docs(helper-rpc): narrow the plan to daemon-owned runs and restart policy, blocked on the orchestrator interface, and move stand-ins, container to host rpc and interactive processes to explore since nothing drives them
- 21a24aee feat(credentials): a browser login checks the server's oauth metadata still names its pinned endpoints, so a moved server fails loudly instead of logging in elsewhere
- 9ed53a22 feat(credentials): a browser login registers its own client for its exact loopback redirect, since mcp servers have no client devsandbox could pre-register
- 81542a11 feat(credentials): the browser login and its refreshes send a pinned oauth resource, as mcp servers require of a token's audience
- daa5001e feat(credentials): an mcp: namespace for built-in kinds and their credentials, so an mcp server's login reads devsandbox login mcp:linear
- 8b4b6bfd feat(credentials): refuse an injected call's insufficient_scope 403 with the host login to run, so a client never starts its own step-up login
- dc5b1d32 fix(run): settle unapproved claim versions before initializeCommand, the services and the image build, so a refused or asked run stops in seconds instead of after the whole build
- 943dd541 feat(credentials): auth routes on a built-in's resource host are refused while a credential is granted, so an mcp server's own oauth endpoints can't mint a sandbox login
- 49a5d41a feat(credentials): replace a sandbox's own token on bare routes while the host grants a credential, so an agent's earlier in-sandbox login stops being used
- de2ba5b6 feat(credentials): bare routes on built-in claims inject calls that send no token, so mcp clients never start their own login
- dfbd5a06 docs(credentials): make mcp servers an active plan that ships native claims and auth routes before npm
- dc2e6bd4 docs(credentials): have run warn about mcp logins left in a sandbox once the broker replaces them
- 1a9f624f docs(credentials): park a devsandbox-registered mcp app and test codex after linear and notion work
- 0f143d10 refactor(inbox): name the wire views as index.d.ts does, so the comments policy sees them as boundary types and the baseline empties
- 44561c05 docs(credentials): settle mcp plan's foreign tokens, wiring scope and order before npm
- 6cde597f chore(ci): move the workflows' comments into the development docs' ci and releases sections, so the pipeline's why sits with the build docs
- 7458daa5 docs(web): close the web-reaches plan; its rules live in the web decisions
- 773eea83 feat(tui): the devices tab toggles each web reach and applies the set, asking first only when network is added
- 3036865c feat(web): reaches are a set of toggles (local, network, tailscale) in config, daemon, api and cli, defaulting to tailscale alone once its node has logged in, else local
- 037f08fe feat(web): serve-web opens one listener per reach and network binds the LAN address only, so a reach that is off answers nowhere
- a22d624b docs(web): plan each reach as its own toggle so tailscale alone opens no localhost listener
- 7e5583f9 docs(web): web-tsnet is built; only its hand checks on a real tailnet remain
- 23cc37d3 feat(web): show the tailnet node's login link in web start, web status and the devices tab, and document the access policy that narrows who reaches it
- f83ba97f feat(web): log the tailnet node in headless with [web] tailscale-auth-key, keep that key out of every other child, and guard the node's state and the daemon config from container binds
- a59ce027 feat(web): the tailscale reach is the dashboard's own tailnet node; drop the tailscale serve front so nothing local can forge a tailnet request and no serve rule is left behind
- 2d8925d4 feat(web): serve-web runs the tailnet node and judges its requests by listener, so a tailnet request is admitted only through the node with its own origin and secure cookies
- a5dd972d feat(web): serve http over a unix socket that admits one peer pid and reads the sidecar's preamble first, so tailnet requests carry facts instead of headers
- 63615879 chore(ci): build, require and vet the tsnet sidecar, and track its go module with dependabot and govulncheck, since a tailscale fix only reaches users through a release
- 89173b2c feat(web): embed the tsnet sidecar for the build's target and parse its preamble and status lines strictly, so serve-web can trust what it says
- 0287f048 feat(web): devsbts, a tsnet sidecar so the dashboard can join the tailnet as its own node without tailscale serve
- d2b68c14 docs(web): step 3 of web-tsnet also closes the killed-daemon 502 limitation
- be704962 docs(web): tailnet policy grants replace the default allow-all, they don't narrow it
- 6a7db300 chore(comments): cut the broker's and guards' headers to their contract, the policy procedure and serving details left to the credentials docs
- bd3383ec test(run): wait for the package index entry before opening the store, since opening it empties tmp under the broker's in-flight fill
- 585e0e12 test(web): retry the wait after the held ones answer, since a slot frees only after its response is sent
- 326952a3 fix(config): escape a bad web reach without the unix-only open module, so the windows build compiles again
- 2f36cbc3 chore(comments): move the manifests' dependency and build choices into decisions and development docs, drop the site's stylesheet banners
- b55ab089 chore(comments): cut the instance, config and runtime headers to their contract, the how now in the instances, config and runtimes docs
- 48eaa7e8 chore(comments): cut the daemon's headers to their contract and drop api docs the d.ts already carries, the how now in the daemon and helper docs
- c82c6988 chore(comments): cut the dashboards' headers, the page's banners and its wire jsdoc, the how now in the dashboard, inbox and web docs
- 7217c5fd chore(comments): cut the helper's headers to their contract, the how and the codec formats now in the helper docs
- f3987e1e chore(comments): cut fleet and machines headers to their contract and the member wire docs into fleet.md, since the policy now counts them
- f484b3bd docs(plans): put the web dashboard on its own embedded tailscale node (tsnet sidecar run by serve-web, devsandbox-<machine>) in place of tailscale serve, so nothing local can forge its way in and no root or serve rule is needed; the 6-digit code stays the only way in, windows means wsl, and how its fixes ship is parked for before v1
- d5e12a17 fix(build): gate linux-only items so macos builds without dead-code warnings
- 29ec1247 test(comments): count every comment past the boundaries against a checked-in baseline, since the skill alone let the swept-out why pile back into module headers and manifests
- deca3dc7 feat(tui): show the web server's last error under its addresses while it runs, so a failed tailscale serve no longer hides behind running
- 05e03290 fix(web): restart on the next free port when the saved one is taken, so another process on 7690 no longer leaves the dashboard restarting with no address or qr code
- 803def84 docs(credentials): explore native mcp server claims, so agents' mcp oauth tokens stay on the host for every agent
- af681071 docs(web-tailscale-socket): explore serving the web dashboard on a unix socket only tailscaled reaches, so nothing on this machine can forge serve's headers
- 79521342 chore(toolchain): bump to rust 1.100.1, the latest stable, since the rust:1.98-trixie image moved to 1.98.1 and left the 1.98.0 pin uninstalled; fetch_update is deprecated for try_update
- c3a92106 feat(tui): a click on a web dashboard address opens it in the browser, or copies it where there is no desktop, since mouse capture keeps the terminal from opening links itself
- 3ad76126 feat(tui): the devices tab title counts the paired web devices, as the inbox's counts what needs you
- 0c62bc88 feat(tui): the qr modal draws quarter-block modules, so a square code is about half as wide as with half blocks
- 77cc68f3 feat(tui): the qr modal sizes modules from the terminal's cell aspect, so the code draws square on fonts taller than 1:2
- ecd664d6 feat(tui): the web dashboard panel shows the qr code only on c, so the devices tab stays compact
- 7254fc32 fix(web): a pairing from an ios tailnet node is named after its admin console name, since ios reports its hostname as localhost
- 8f5bfcff docs(web): close the web-tailscale plan now that every step landed, listing the forged forwarded address and re-pairing after a switch as known limitations
- d3345781 feat(web): a device pairing through tailscale serve is named after its tailnet node, so the approval shows whose phone is asking
- 76bb7b0d feat(web): the daemon fronts the web dashboard with tailscale serve when tailscale is ready, making https on the tailnet the default reach, so a phone reaches it anywhere and no cookie crosses the network in plain http
- 3bc6603c feat(web): serve-web admits its tailnet name behind tailscale serve, wanting an https origin, setting secure cookies and counting each device by serve's forwarded address, so the daemon can front it with serve next
- 96c5d265 feat(tui): the devices tab picks where the web dashboard is reached before starting it, and e switches it, warning before plain http or a re-pair
- f14ed976 feat(web): [web] reach picks where the dashboard is reached, this machine or the network, in place of a listen address, so a start can offer choices and tailscale can join them
- e8183d8c feat(drift): say why a container drifted: config, build, and which build parts moved
- b84624e3 docs(plans): explore checking claim approval before run builds, since a refused run now waits through the whole build first
- 156fa351 fix(runtime): wait one pipe grace for stdout and stderr together, so a grandchild holding both pipes costs 1s, not 2s
- 904c1ac9 docs(web): close the web pairing plan now that every step landed, keeping its one unrecorded rule in the web decisions
- 545fc241 feat(web): retire the node server now that serve-web does everything it did, keep pnpm dev as vite proxying to it, and document how to build and run a dev build
- 4d2d7d12 docs(web-tailscale): plan choosing where the web dashboard is reached, with tailscale serve as the https default, so a phone reaches it off the local network and no cookie crosses it in plain http
- c33855cd docs(web): step 3 of web pairing has landed, the node server's retirement is what's left
- 3b13a15b feat(tui): the devices tab starts and stops the web dashboard and shows its address as a qr code, so a phone pairs without typing a url
- d74fe1fb feat(web): the daemon runs serve-web as a supervised child, on with devsandbox web start and kept on across restarts, so the dashboard no longer needs a checkout and node
- 249b5e03 feat(web): serve-web runs the page's terminals on a pty, hung up with their process group when the page goes or the device is revoked, so the rust server replaces node's last route
- f5aec948 feat(web): serve-web streams the live state, runs start, stop and rebuild and ends sessions, as the Node server does, so the Rust dashboard shows and drives every sandbox
- 7d5a6c5e feat(web): devsandbox serve-web serves the embedded page and the pairing door from Rust, as the Node server does, so the daemon can run the web dashboard with no Node or checkout
- ebb64d2b feat(web): a small blocking HTTP and WebSocket server with total deadlines on heads, bodies, frames and writes, so the Rust web dashboard faces the network without a framework and no slow client can pin its threads
- 0f0467d0 feat(tui): a pairing modal that opens when a web device asks and takes the code it shows, so a browser is approved from the dashboard as permission requests are, and never by a yes alone
- c445f5dd feat(tui): a Devices tab listing pairing requests and paired web devices, with rename and revoke, so the dashboard shows who can reach the web dashboard and cuts one off without a terminal
- 8cc61bcb feat(web): admit browsers as devices paired through the daemon by a typed code instead of the run's token link and one-time QR links, so no secret sits in a URL or scrollback, devices survive restarts and a revoked one is cut off at once
- 472617aa fix(serve): point the pairing popup at devsandbox web approve only, since the dashboard can't approve a device yet
- d01ddb22 feat(web): devsandbox web devices|rename|revoke|pending|approve|deny, so a device can be approved by its code, renamed and revoked from a terminal as well as from the TUI
- 6a56c044 feat(serve): pair web devices through the daemon's API (open, wait, decide, list, rename, revoke, verify) on a local-only web topic with a desktop popup, so the TUI, the CLI and the web server share one device list and no fleet peer can let a browser in
- b5f18a62 feat(web-devices): a device store keeping only token hashes and an in-memory pairing registry approved by the typed code, bounded since anyone on the network can open a request, and the key guard covering the device file a sandbox could otherwise write itself into
- e51a04e6 docs(web-pairing): plan the daemon serving the web dashboard and devices pairing by a typed code, so the run token and its links go and paired devices survive restarts and can be revoked
- fda8cc92 feat(web): a browser dashboard for every sandbox and instance, live, with start, stop and rebuild, and terminals (shell or zidane) in tabs with their own routes, so sandboxes can be driven from a browser or a phone on the same network without a terminal
- 3ce4192f fix(sessions): hold a reattach's off-by-one size before the real one, since a shell reads the size when it handles SIGWINCH and redrew nothing when both landed at once, leaving a blank screen
- 9ea14c4f chore(comments): move why curve25519-dalek is optimized in dev builds from Cargo.toml into the cross-cutting decisions
- 7a428765 test(fleet): replace fixed waits with signals across the runtime, dispatch, mux, transfer and helper takeover tests, and skip pulls of images already present
- e68d91f1 chore(cargo): optimize curve25519-dalek in dev builds, since unoptimized ed25519 verifies dominate the fleet tests
- bd9456ba test(broker): stop waiting for a log line that never comes, halve the hold timings with the same ratios, and wait for a stalled websocket to settle instead of sleeping
- ab58eedd test(machines): use the fast watcher tick, release slow verbs on a go file instead of sleeping, and shorten the idle wait of the failing dial test
- db8884c3 test(serve): test seams for the watcher tick, the report debounce and the peer link's agent probe, so in-process daemons stop rounding every shutdown and graph wait up to production intervals
- 27b23cf3 test(devsbd): share one container across the forward and endpoint phases, wait for the outbox to drain instead of a fixed quiet window, and set the independent containers up in parallel
- d9c1d986 test(run): share one container run between tests with the same setup, fold the hand-built derived image test into the feature one, and mock api.github.com so the broker test never waits on the real network
- 55d865e6 chore(ci): cache the workspace crates too, since the devsandbox crate is most of the test jobs' compile time
- 68258c70 test(run): wait for the placed package cache to commit its entry, since the broker answers the client before it stores the body
- 15a9cc8f docs(npm-registry): a running daemon is taken over when the broker file changed, not left alone
- c9fb3bed test(broker): open the first capped relay before the second, so the test answers the first caller's relay and not whichever opened first
- 9052c4ec fix(devsbd): replace a same-build helper daemon that read a stale broker file, so the boot hook's daemon started before start rewrites the file no longer keeps the previous start's phantom files and listeners
- 5446b21f chore(ci): cache cargo builds in the test jobs and drop the docker job's cargo check, which cargo test already covers
- c1845f28 test(devsbd): wait out the other proxy host's caps before polling for the refusing route, so a not-yet-routable bridge no longer panics the test
- d0ead76e fix(fleet): drop the route-socket test's open routed links before shutdown, so its daemon no longer lame-ducks for 10 minutes on them
- 2e8826dd docs(guard): close the git-guard-asks plan now that every step has landed, with its changelog entry
- 52c3242e feat(inbox): ask about each set-aside git change in the Inbox too, host-written and hidden from sandboxes, so dashboard users answer without a terminal
- 677bb565 feat(guard): ask on the terminal whether a set-aside change was yours after a command succeeds, in plain words and escape-free, so keeping one needs no command to learn
- b20e5a48 feat(guard): pass a held URL as any https or ssh URL of the same repo and user, so switching origin's scheme needs no answer, failing closed on anything that could connect elsewhere
- f568e7b7 feat(ask): filter long prompt lists by typing, move with the arrows only, and drop hotkeys past three choices so a letter has one meaning per list
- d2e5b573 fix(exec): pick only running instances when the name is missing, in-flight lifecycle steps included
- aa07cbb7 feat(guard): trust origin as the git guard's check 6 does instead of a first-use pin, so one mechanism decides and trust-origin is gone
- 54a029fd feat(cli): pick a missing instance on a tty and fail with clap's usage error off one, and ask run's sandbox then where to run it, so every verb asks and errors the same way

</details>

## 0.13.1

Every command's output now uses the same colours on a terminal, with `--color` and `DEVSANDBOX_NO_COLOR`/`DEVSANDBOX_FORCE_COLOR` to turn colour off or force it on. A registry feature whose tag moved (`gh:1` getting a fix) is pulled again, and instances built from the old release now count as drifted.

### Added

- **Colour across the CLI, with one meaning per colour.** Tables (`ls`, `ps`, `services ls`, `inbox ls`, `machine ls`, `access pending`), `access ls`, `inspect` and every command's result lines use the same scheme: names bold cyan, success green, warnings and pending items yellow, failures red, ids, timestamps and no-ops dim, and suggested commands highlighted. The `warning:`, `note:` and `error:` prefixes on stderr and a failed command's `Error:` are coloured too. `run`, `rebuild`, `start`, `stop` and `rm` colour their output even when the daemon runs them, here or on another machine.
- **`--color auto|always|never` and `DEVSANDBOX_NO_COLOR` / `DEVSANDBOX_FORCE_COLOR`.** Colour is on by default only on a terminal. The flag wins, then the `DEVSANDBOX_` variables, then the standard `NO_COLOR` and `FORCE_COLOR`. Forcing it on keeps colour through a pipe; `--json` output is never coloured.

  ```bash
  devsandbox --color always access ls | less -R
  DEVSANDBOX_NO_COLOR=1 devsandbox ps
  ```

### Fixed

- **Registry features refresh when their tag moves.** A cached OCI feature used to stay at its first pull forever, so a mutable tag like `:1` never picked up fixes. Now every fetch (`run`, `rebuild`) checks the tag's digest, at most once every 5 minutes per tag, and pulls again when it moved. An unreachable registry warns and uses the cached copy. The new digest counts as config drift, so `rebuild` rebuilds instances built from the old release without `--force`.

<details><summary>Commits</summary>

- 4eb52cb4 chore(comments): leave the colour precedence to its test and decisions.md, not the style module header
- c6deb741 feat(features): re-pull a registry feature whose tag moved, checked at most every 5 minutes, and count the new digest as drift so instances built from the old release get rebuilt
- c35db6c6 feat(serve): colour a daemon-run verb's output when the client's terminal would, by setting the decision in the env the request already carries
- 510aec5e feat(cli): colour the remaining command reports by role, success green and no-ops dim, so every verb reads the same on a terminal
- d47c8cb0 feat(cli): colour the warning:/note: prefixes and the Error: of a failed command on stderr, through one macro pair instead of hand-written prefixes
- 4eacd8df feat(cli): one colour scheme by role with --color and DEVSANDBOX_NO_COLOR/FORCE_COLOR, so tables and access ls colour alike and can be forced on or off

</details>

## 0.13.0

Endpoints now serve any agent: a socket server that speaks first, a stdio agent spawned per stream, a client that connects to a socket, and instances on other machines. Claude Code and Codex get model access through built-in `anthropic` and `chatgpt` claims: log in on the host (a pasted `claude setup-token` token, or `devsandbox login chatgpt`), or with the agent's own login in the sandbox (`/login`, `codex login --device-auth`), and the real tokens stay on the host either way, renewed there, so the agent stays logged in. Sandboxes placed on another machine get credentials too. A guard now undoes what a sandbox plants in your checkout's `.git`, and `checkout = "clone"` gives a sandbox a clone instead, so it never touches your `.git` at all. An upgrade or a restart of the daemon or the helper no longer cuts model streams, pushes, endpoint sessions or open permission requests. Instances with a credential claim need a one-line edit to `state.toml` before this version can read it.

### Added

- **Endpoints for any agent.** A socket endpoint with `"caller": "none"` gets no caller line, so the client's bytes are the first the server reads, for a server whose protocol owns them, such as codex's app-server and its WebSocket upgrade. A `command` endpoint spawns its command for each stream, with the stream as its stdin and stdout, for an agent with no socket server such as Claude Code's `-p` stream-json mode. The command runs as `devsandbox exec` runs one: same user, same env, in the workspace. It is killed when the stream ends. `devsandbox endpoint --listen <path>` serves an endpoint on a local unix socket instead of stdio, one stream per connection, for clients that connect rather than spawn (`codex --remote unix://<path>`). It runs until interrupted and removes the socket on exit.

  ```json
  "endpoints": {
    "codex": { "socket": "/run/codex.sock", "caller": "none" },
    "claude": { "command": ["/usr/local/bin/claude", "-p", "--verbose", "--input-format", "stream-json", "--output-format", "stream-json"] }
  }
  ```

  ```bash
  devsandbox endpoint --listen /tmp/codex.sock web codex
  ```

- **Endpoints on other machines.** `devsandbox endpoint <machine>/<instance> <endpoint>` opens the endpoint of an instance that fleet member lends you (as it would lend a terminal) over the fleet link, through your own daemon, so a GUI reaches a remote agent with the same call it uses locally. A stopped instance is started there first unless you pass `--no-start`. `--listen` works the same way.

  ```bash
  devsandbox endpoint laptop/web claude
  ```

- **Model access for Claude Code: the built-in `anthropic` claim.** devsandbox now ships the claim, and a feature only wires it (an env var or a token file, and the CA), so model access is one credential on the host rather than a claim per agent feature. Several features in one sandbox (Claude Code and zidane, say) share its one credential and phantom. A built-in claim is never put to you for approval. The broker lets through the model routes and the reads Claude Code makes at start, and refuses everything else on `api.anthropic.com`, including the route that mints an API key. On Anthropic's login and token hosts it refuses every request in OAuth's error shape, apart from the login it brokers (below). `devsandbox login anthropic` takes a pasted `claude setup-token` token (it lasts a year) with no approval question. Before the paste it shows a note on the token's terms, and it refuses a phantom pasted back. The `claude-code` feature wires the claim, gives each instance its own config dir and declares a stream-json `claude` command endpoint.

  ```toml
  [sandbox.web.features]
  "ghcr.io/devsandboxes/features/claude-code:1" = true
  ```

  ```bash
  devsandbox login anthropic   # paste the token `claude setup-token` printed
  ```

- **Claude Code's own `/login` works in a sandbox, and the sandbox never gets the tokens.** When Claude Code opens the login page through devsandbox's opener, the host swaps in its own PKCE challenge and the paste callback, so the code you paste back is only usable with the host's secret. The broker redeems it on the host and opens a login permission request naming the account, and whether the credential is new or what confirming it overwrites (a pasted token, a login, its expiry). Confirm it with `devsandbox access approve R-…` (once only; `--name` picks a new credential's name), or `o` in the dashboard, while Claude Code waits. Deny it with `access deny` or `d`. The host stores the tokens and keeps them renewed, and Claude Code gets phantoms for both the access and the refresh token. If the credential changed while the request was pending, nothing is stored. A link opened by hand can't be brokered: it fails with `invalid_grant`, or a desktop notice says why. `run` warns when the sandbox's own `BROWSER` bypasses the opener. Only a claude.ai login works, not a Console one.

  ```bash
  devsandbox access pending
  devsandbox access approve R-7Q2M9XK4TB0D --name claude-work
  ```

- **Model access for Codex: the built-in `chatgpt` claim.** Codex with a ChatGPT login gets what Claude Code has. The broker lets through the model routes and the account reads a session makes, and refuses everything else on `chatgpt.com`, including the routes that mint a real token, so image generation, connector apps and plugins are refused too. Codex's WebSocket goes through the broker as well, so its turns run over its own transport. A session is closed after 5 idle minutes or an hour, and Codex connects again at its next turn. `devsandbox login chatgpt` runs ChatGPT's device code sign-in on the host: enter the code it prints at `https://auth.openai.com/codex/device`, and the host keeps the login renewed. A Codex instance created after that starts logged in, its `auth.json` written at `run` with phantoms only. The `codex` feature wires the claim, gives each instance its own Codex home and declares a `codex` command endpoint that serves Codex's app-server.

  ```toml
  [sandbox.web.features]
  "ghcr.io/devsandboxes/features/codex:1" = true
  ```

  ```bash
  devsandbox login chatgpt
  ```

- **Codex's own `codex login --device-auth` works in a sandbox, and the sandbox never gets the tokens.** The broker swaps each value of the device login for a phantom (the handle Codex polls with, then the code and verifier it gets back), so nothing the sandbox holds can be redeemed. Enter the code on OpenAI's page in any browser, then confirm the login request on the host as for Claude Code. Codex gets phantoms that carry the real tokens' claims, since it reads its plan and expiry from them, and a refresh phantom. Plain `codex login` is refused, since its browser login would hand the sandbox a code it could redeem, and the refusal names `--device-auth`.

- **Brokered agents stay logged in.** The broker answers a refresh from the sandbox itself: Claude Code and Codex get their phantoms back with the real token's remaining life, while the host renews the real token behind them. Neither has to log in again when its access token expires.

- **Sandboxes placed on another machine get credentials.** A sandbox you place on another machine of your fleet gets phantoms like a local one, and the real tokens stay on the machine you placed it from. Its logins (the tool's own `/login` or `codex login --device-auth` included), its credentialed calls, the repo and org fences, its permission requests, its WebSockets and its LFS transfers all go through that machine, where you answer its asks. Calls that carry no credential stay on the machine running the sandbox, so public installs and anonymous reads keep working while your laptop sleeps; a credentialed call then gets a `503` with `Retry-After`. A claim version the placed sandbox needs that you haven't approved refuses its `run` until you run `devsandbox access approve <credential>` on the machine you placed it from. A `devsandbox login` or `access revoke` there reaches placed sandboxes without a rebuild.

- **Tag pushes and branch deletions over `git push` wait for you.** Pushing a tag or deleting a branch with `git push` now waits for your approval, as it already did through gh's API, in the dashboard, the desktop popup or with `devsandbox access approve <request>`. Pushing a branch doesn't ask. A push you refuse fails with the reason on the ref (`! [remote rejected] v1 (…)`) and what to do, instead of "the remote end hung up". Signed pushes (`git push --signed`) are refused.

- **Features can make their own mounts read-only.** The feature schema has no `readonly` on mounts, so `customizations.devsandbox.readonlyMounts` lists the targets of the feature's mounts to mount read-only. A shared dir an agent trusts can then not be changed from one sandbox for the others. A sandbox mount on the same target still replaces it.

  ```json
  "mounts": [{ "type": "bind", "source": "${sharedVolumes}/zidane-skills", "target": "/var/lib/zidane/skills" }],
  "customizations": { "devsandbox": { "readonlyMounts": ["/var/lib/zidane/skills"] } }
  ```

- **`gc` reaps per-instance bind dirs left behind.** `run` now records every per-instance bind dir it creates, so `gc` removes the ones whose instance left some other way than `rm`. That way a Claude Code or zidane config dir doesn't outlive its instance. Dirs created before this release aren't in the record.

- **A guard on your checkout's git.** A sandbox binds your checkout with its `.git`, so code in it could plant something your own git then runs as you on the host, or point your git at another repo. devsandbox now sets aside what a sandbox plants there: config keys that run commands, hooks, pointers to other git dirs, remote URLs outside the fork networks of the sandbox's fenced repos, nested git dirs and an index git can't read. It puts back the last good copy moments after the write while the daemon runs, and otherwise at `run`, `start`, `stop` and `rm`. What your checkout had before its first `run` stays. Hooks the sandbox sets (husky, lefthook, pre-commit) keep running in the sandbox, never in your host git. Each item set aside is told with an id: `devsandbox guard ls` lists them, `devsandbox guard keep <id>` puts one back and keeps it from then on, and `git-guard = false` on a sandbox or a `folders` entry turns the guard off. A checkout that set `alias.*`, signing keys or a diff driver (bun's `diff.lockb.textconv`) before its first `run` can now run sandboxes instead of being refused by devsandbox's own host git, which also accepts gh's `remote.*.gh-resolved` and the sparse-checkout and maintenance keys git writes, and refuses `extensions.partialclone`. The guard is best effort: opt-in clones of your checkout (below) are the full protection.

  ```bash
  devsandbox guard ls
  devsandbox guard keep G-7Q2M9XK4TB0D
  ```

  ```toml
  [sandbox.web]
  git-guard = false
  ```

- **Opt-in clones: a sandbox that never touches your `.git`.** `checkout = "clone"` on a sandbox or a `folders` entry gives the sandbox a full clone of your checkout instead of the checkout itself, so code in it can never touch your checkout's `.git`. The clone is seeded at the folder's first `run` with your checked-out branch and its uncommitted work, every other branch and tag, and your remotes; ignored files stay behind. Repeat instances and dispatcher children get worktrees of the clone. Each `run` brings your newer commits into the clone as `checkout/<branch>`, for a `git merge checkout/main` in the sandbox, or a repeat instance's `run --base checkout/main`. `devsandbox fetch <instance>` brings the instance's branch and uncommitted work back into your checkout as refs under `refs/devsandbox/clone/<instance>/`, leaving your branches, index and working tree as they are. Switching `checkout` takes a `devsandbox rebuild`; switching back binds your checkout again. The clone stays until you delete it: `rm` of its last instance, and a switch back, say where it is. Unix only.

  ```toml
  [sandbox.web]
  folder = "../web"
  checkout = "clone"
  folders = { "/workspaces/lib" = { path = "../lib", checkout = "bind" } }
  ```

  ```bash
  devsandbox fetch web
  git log refs/devsandbox/clone/web/wip
  ```

### Changed

- **Upgrades and restarts keep open streams.** A draining daemon hands new connections to its successor and stays alive as a lame duck for the streams already open on it (model responses, long pushes and uploads, endpoint sessions, terminals) for up to 10 minutes. A new helper inside a container takes over the running one's listeners while the old one finishes its streams. Open permission requests are kept on disk, so after a restart `access pending` still lists them, `access approve|deny` answers them, a retried call joins them and `devsbd access wait` waits on them again. Login requests are the exception: they live in memory only. A daemon run by `serve install` still restarts without a lame duck, and an endpoint stream to another machine ends when either daemon drains.

- **Phantom files reach per-instance mounts.** A credential claim's token file under one of the instance's own volumes or bind dirs (named with `${instance}` or `${devcontainerId}`) is now written, so an agent that reads its token from a per-instance config dir gets its phantom. Under a shared mount it is still skipped with a warning.

- **Features' lifecycle commands run.** A feature's `onCreateCommand`, `postCreateCommand`, `postStartCommand` and the other hooks now run before the sandbox's own command for the same hook, features in install order, as the devcontainer spec has it. They run on `run`, `start` and the boot hook. A feature can now seed its tool's state, such as Claude Code's onboarding in a per-instance config dir.

- **`run` warns about per-instance bind dirs that won't work.** One that may be unwritable under `identity = "image"` on a rootless runtime is flagged, and so is one that already existed and isn't this instance's: phantom files skip it, and `rm` keeps it.

- **A pending permission request tells an agent to wait.** A call refused because its request is still unanswered now says what to do as `devsbd access wait <request>, then retry; on the host: devsandbox access approve <request>`, so an agent blocks until you answer instead of reading the refusal as a failure and giving up.

- **Replying to pull request review threads works with the gh feature 1.3.4.** `pr.write` now covers review comment replies, edits and deletes, and resolving and unresolving review threads, so a fenced sandbox's agent can answer review comments instead of being refused.

- **An instance with a credential claim needs its `state.toml` edited.** A claim now records every feature wiring it, so a `state.toml` holding claims written by an earlier release fails to load, and every command, `rm` included, stops with ``invalid state file …: unknown field `feature` ``. Turn each claim's `feature = "<ref>"` into `features = ["<ref>"]` by hand. With the default data dir, that is:

  ```bash
  sed -i 's/^feature = \(".*"\)$/features = [\1]/' ~/.local/share/devsandbox/state.toml
  ```

  The files this release writes (`state.toml`, the credentials store) also have fields an older devsandbox can't read.

- **The docs site trades its examples for a short Advanced section.** It has GitHub & Git, Agent secrets (Claude Code with its login on the host), Features (claims, updates, endpoints), Profiles, links & ports, Services & caches, Port a devcontainer.json, and Multiple devices (formerly Other machines). Old `/examples/…` and `/docs/machines` links redirect to their new pages.

### Fixed

- **Installs through the package cache are no longer minutes slower than direct.** The daemon fetched package metadata from the registry uncompressed, and pnpm 12 fetches full metadata for every dependency, so a cold install moved several times more data than it does direct (about 580 MiB instead of 130 MiB for an 800-package install) and printed `Request took …ms` warnings. Metadata and anything else the cache doesn't keep now comes back compressed as the tool asked, over connections to the registry that stay open between requests. Each `packages` line in `access.log` now records `ms` and `bytes`.

- **An instance name the runtime can't take is refused up front.** `run --name` (and a default name taken from a sandbox key) accepted any text, so a name with a space, a `/` or another character a container name can't hold failed only at the container's creation, leaving a failed instance to `rm`. `run` (a placed one included, before any code moves) and `rename` now share one rule, checked before anything is recorded: a letter or digit first, then letters, digits, `_`, `.` and `-`, at most 200 bytes, with no `..` and not ending in `.` or `.lock`, since git takes the name in the default branch. A `/` is refused with a reminder that `<machine>/<instance>` names another machine's instance.

- **`rm` deletes per-instance volumes again.** Since 0.11.0, `state.toml` recorded an instance's bind specs instead of the volumes named with `${instance}` or `${devcontainerId}`. As a result, `rm` and a failed `run`'s rollback left those volumes behind, and the check that keeps other instances off them couldn't see them. An existing instance gets the right list at its next `rebuild`, so rebuild it before `rm`. Volumes that an earlier `rm` left behind stay until you remove them with `docker volume rm`.

- **Files created in a sandbox are no longer world-writable under rootless docker.** dockerd's umask 0 reached every exec, so `devsandbox exec`, the dashboard's terminals, lifecycle commands and the helper now run with umask 022. VS Code's own execs and a plain `docker exec` keep the runtime's umask.

- **A per-instance bind dir stays a dir whatever the instance's name.** Whether a missing bind source becomes a file or a dir was guessed from the substituted name, so `${sharedVolumes}/claude/${instance}` became a file for an instance named `web.2`. The guess now reads the source as written. `sourceKind` (`source-kind=` in the shorthand) sets it outright, for example for a dotted dir.

  ```toml
  mounts = [{ source = "${sharedVolumes}/conf.d", target = "/etc/app/conf.d", sourceKind = "dir" }]
  ```

- **A command endpoint that fails says why.** One that exits at start (a missing flag, say) used to look like a silent EOF. Its exit status and the tail of its stderr now go to the daemon's `serve.log`.

- **The dashboard's tables no longer snap back when you scroll up.** Each table keeps its scroll offset, so moving back up scrolls only at the top edge, and ▲/▼ on the border mark rows out of view.

- **Full-screen apps survive a reattach.** Reattaching to a terminal session only got the program's redraw, which doesn't repeat the alternate screen and mouse modes it set once, so an editor or a TUI came back drawn over the shell's scrollback and deaf to the mouse. The session now replays those modes on reattach.

- **Named volumes the image seeded stay writable on rootful docker.** When your host uid differs from the image account's (uid 1000 in most images), devsandbox moves the account to your uid and re-owns its home, but stopped at a named volume mounted under it. A volume the image had seeded with the account's files, such as a feature's config dir, stayed owned by the old uid, so the account couldn't write there and the credential phantom file meant for it was never written. Those volumes now move with the account.

<details><summary>Commits</summary>

- cab9c900 test(broker): send a test request's head and body in one write, since the broker refuses an auth host request from its head and closes, so a second write could hit a broken pipe
- d06b9b1c test(fleet): record a request in the stub member before answering it, since push returns on the answer and the test could read the record before the stub thread wrote it
- 2512bae6 fix(git-guard): bind a recorded hooks symlink's end at its path in the container, resolved by devsandbox, since crun refuses to make a mount point through a dangling link and podman runs failed
- 57ef17d2 test(nofollow): hold the old file by a hard link in the restore test, since ext4 reuses a freed inode number and the bare inode check failed on ci
- cb64f9dc fix(broker): keep fresh_id outside the unix-only asks module, since the git guard mints its ids on every platform and the windows build failed without it
- b80f2b8a docs(changelog): say the codex feature is published, note the session reattach fix, and drop the agent model logins from in progress, since the zidane and codex features that were left have shipped
- a9b9f153 fix(identity): move a named volume the image seeded with the account's old ids along with a rootful remap, since the home's walk stops at its device and left the account unable to write there, so a phantom file on a per-instance volume was never written when the host uid isn't the image's
- e5a2fdd0 docs(packages): explore a daemon-kept packument cache, since a shared pnpm metadata volume would let one sandbox plant metadata another trusts
- 9f188bf2 fix(packages): pass metadata through compressed and over kept-alive upstream connections, so installs through the cache stop moving several times the bytes direct ones do
- 6600fd4f docs(machines): delete machines-next, whose items shipped or moved to fleet step 15 and a parked vscode line, and list the unlisted explore plans in status
- 4f1f2297 docs(background-agents): retire the shipped endpoint phases into an agents behind instance endpoints decision, so the plan holds only agent-to-agent reads and the work outside this repo
- 85582331 docs(helper-rpc): retire the shipped steps 1-3 and 8 into the helper docs and a host to daemon rpc decision, so the plan holds only steps 4-7
- f9b3f6ee docs(fleet): retire the plan's shipped steps 1-12 into the living docs, their numbered decisions into named daemon decisions, so the plan holds only step 13 on and nothing cites a plan decision by number
- 57c72be9 docs(credentials): delete the built credentials plan's pointer stub and its planned entry in status, since every step shipped and the living docs hold it
- deb74d05 fix(run): check an instance name against one rule shared with rename before anything is recorded, so a name with a space, a slash or a character docker or git can't take is refused up front instead of failing at create and leaving a failed instance
- 4260b9ac docs(npm-registry): rest the plan's placed-instance design on the built CRED relay, so placed sandboxes get the npm claim through their placer instead of being skipped
- 25591e65 docs(site): list streams kept across upgrades as built, since the lame duck and helper takeover shipped, and drop the stale open question
- fa84ada9 feat(rebuild): switch an instance between its checkout and its clone when checkout changes, leaving the clone in place, and retire the built git-guard plan into the living docs, status, changelog and site
- b415bc55 feat(fetch): land a local clone instance's branch and wip snapshot in your checkout under refs/devsandbox/clone, through the same verified bundle a placement's fetch-back uses, so work done on a clone comes back without a push
- d6c2b789 feat(run): fetch your checkout's newer commits into its clone at each run and give repeat instances, dispatcher children and folders entries worktrees of the clone, so clone mode works with every instance shape without ever binding your checkout
- 8b7fb994 feat(run): checkout = "clone" binds a full clone of your checkout, seeded with its branches, tags and uncommitted work and fenced from every mount, so a sandbox never holds your checkout or its .git
- d9bb8d01 docs(credentials): retire the built credentials plan, moving its ideas weighed into the decisions and the push presence step into status, changelog and site, so the plan is a pointer to the living docs
- 82184e54 feat(broker): ask before a tag push or branch deletion over git as over gh's API, holding the push's pack unread until the answer and refusing with a per-ref report-status git prints, so no tag or deleted branch gets past you through git push
- adc93f10 feat(broker): parse a receive-pack request's commands without reading its pack and write report-status refusals git prints per ref, so the broker can ask before a tag push or branch deletion and say why it refused one
- 1eda0be1 docs(credentials): move the shipped CRED relay for placed instances out of the plan into the living docs, status, changelog and site, so the plan holds only push presence
- bf3dc939 feat(broker): keep a placed instance's lfs handles on its placer, relaying the worker's lfs listener over CRED, and relay devsbd access wait to the placer's asks, so placed sandboxes push and pull lfs objects and agents wait on the user's answer without the storage headers ever reaching the worker
- 5f9b6654 feat(broker): carry a placed instance's websocket session over its CRED stream after the placer's 101, so codex's native transport works in a placed sandbox with the token injected only on the placer
- 77da3028 feat(broker): relay a placed instance's calls under a granted claim to its placer over CRED, which injects, fences, asks and masks as for its own instances while calls without the phantom stay on the worker, so a placed sandbox uses the credential it was given without ever holding it
- 8de4b084 feat(broker): relay a placed instance's login traffic and authorize opens to its placer over CRED, which runs the exchange, device poll and refresh against its own flows and store, so a tool's own login in a placed sandbox works and its tokens stay on the member that placed it
- 6f740d16 feat(fleet): resend a placed instance's wiring once its placer is reachable and have the placer push each placement's claim states and access table when its home or config changes, so a login or revoke on the placer reaches the worker without a rebuild
- 8626bdc6 feat(claims): wire a placed instance's claims through its placer over CRED, which checks them against its own config and home and answers granted or none with phantom files filled from its store, so a placed sandbox gets phantoms like a local one instead of nothing
- 03a86f9a feat(fleet): record each placed run on the placer before it is forwarded, with a placement id it mints, the profile it chose and its checkouts' remotes, and pass the id to the worker, so the placer can later answer that instance's credentials by key and id
- 49626a40 feat(fleet): add the CRED link channel with request and answer lines and the proven member key handed to each op, so a worker can reach the member that placed its instance about that placement's credentials
- f972b5f8 docs(git-guard): move the shipped guard out of the plan into the living docs, status and changelog, so the plan holds only opt-in clones and the guard reads as built
- 1693f632 feat(serve): watch each running instance's bound git dirs from the daemon and run the git guard moments after a write, putting a swapped .git back from the dir the watch holds open, so a plant is undone before your next git status rather than at the next devsandbox command
- 7f9f07d5 feat(git-guard): bind each instance's own hooks dir over the git dirs' hooks and move a core.hooksPath the sandbox sets into its own system git config, so husky, lefthook and pre-commit hooks keep running in the sandbox and never in your host git
- 8cb4702b feat(git-guard): set aside a remote, pushurl, submodule or lfs url that isn't recorded nor in the fork network of a repo the sandbox is fenced to, and a branch or push default naming no remote git would read, so a sandbox can't aim your git push at another repo or a planted path
- 9465d4fc feat(git-guard): read each index through host_git_index and set aside a gitlink .git, a nested .git or bare git dir along tracked paths and a git init of a bound folder, so a planted repo can't run in your git status; a good index git can't read for another reason is told and left
- 5fe4e488 feat(guard): guard ls shows what the git guard set aside, guard keep records it as yours and writes back the verified bytes, git-guard = false turns it off once every running binder says so, and host_git lets through recorded keys its argv neutralizes or never reads, so a checkout with bun's textconv or aliases still binds
- e4002f5f feat(git-guard): record each bound checkout's git at its first run and, at run, start, stop and rm, set aside what a sandbox planted in its git dirs since, putting back the last good copy, so your own git stops running or following what the sandbox wrote
- 6abc1206 refactor(git): list every pointer and refused key as findings host_git refuses on, so the git guard acts on the same definition of dangerous; read configs without following symlinks, turn lazy fetches off and refuse partialclone, and allow the gh, sparse and maintenance keys git and gh write
- fe3d84c3 feat(broker): name devsbd access wait in a pending refusal's do, so an agent that meets an ask waits for the answer and retries instead of reading it as a failure and giving up
- eaacdee1 docs(credentials): plan npm's registry as devsandbox's first native claim, wired in every js sandbox with no feature so a later devsandbox login npm turns on private installs and fenced, asked publishes without a rebuild, and never makes a sandbox that doesn't use it worse than today
- c2e1d516 docs(credentials): fold the four credential plans into credentials and git-guard
- 2053beb0 fix(sessions): replay alternate screen and mouse modes on reattach
- 9fd67ee7 docs(credentials): mark agent-credentials step 3 shipped in the plan, status, site and changelog, so codex support and the brokered refresh read as built and step 4 as next
- b7868720 feat(instance): fill a phantom file from the home's login at run, so a new codex instance starts logged in with jwt phantoms in its auth.json instead of logging in again and re-confirming a replace
- 102c51e8 feat(login): devsandbox login chatgpt runs openai's device login on the home through the claim's own device endpoints, replacing the pasted access token that nothing renewed
- f0be8f67 feat(broker): broker codex's websocket on the routes a claim opts in, the handshake decided and injected like any call and the session relayed opaquely by a poll-driven pump with idle, age and backpressure bounds, so codex runs turns over its native transport
- 865d9764 feat(broker): answer codex's json refresh with fresh jwt phantoms and renew chatgpt in json with the record expiring at the access token's own exp, so a brokered codex stays logged in without a refresh loop or a real token in the sandbox
- 3fee6f4d feat(broker): broker codex's device login with phantom device handle, code and verifier swapped back on the poll and the exchange, confirmed at the home and answered with jwt phantoms, so codex logs in from a sandbox that never holds anything redeemable
- 55c848c2 feat(builtin): ship a chatgpt claim scoped to codex's session calls, with its browser login refused toward --device-auth, so codex gets the same fail-closed, deny-by-default model access claude code has
- 484a2c77 feat(credentials): jwt phantoms carry the real token's claims with their own iat and exp and the instance's phantom as signature, known by that segment, so codex can decode its tokens and a re-minted phantom stays the same phantom
- 04b92603 fix(tui): keep each table's scroll offset across frames so moving back up scrolls only at the top edge instead of snapping back, and mark hidden rows with ▲/▼ on the border
- 578621a8 feat(broker): answer a refresh grant carrying the instance's own refresh phantom with its phantoms while the home renews the real token, so a brokered claude code keeps working past its access token's expiry without logging in again
- 14b0ddb4 feat(features): customizations.devsandbox.readonlyMounts makes a feature's own mounts read-only, since the feature schema forbids readonly on mounts and a shared dir an agent trusts must not be writable from one sandbox for the others
- 9b83f51c docs(site): replace the examples with a short advanced section (security, features, profiles, services and caches, devcontainer porting, multiple devices), so readers find each topic in one place instead of skimming recipes
- 8b0ff196 docs(changelog): write the unreleased section for everything since v0.12.0, so the next release body is ready and the state.toml claim edit is spelled out for upgraders
- 1cc88e28 docs(status): a command endpoint failing after it closed stdout goes unreported past EXIT_WAIT
- a8abc5b1 docs(plans): close agent feature gaps, every step shipped with its rules in the instances, helper and credentials decisions and its limitations in status
- 5bd2a150 feat(gc): a host-side record of the per-instance bind dirs run made lets gc reap the ones whose instance is gone, re-checked against state before each delete, so a claude or zidane config dir doesn't outlive an instance removed some other way than rm
- c8f3a992 feat(run): warn when a per-instance bind dir may be unwritable under identity = image on rootless runtimes, or already existed and isn't this instance's, so a config dir that never persists or never gets phantoms is no longer silent
- 15d9692c feat(access): a login request on an existing credential says what confirming it overwrites, a pasted setup-token or a login, and refuses to store if that changed during the hold, so replacing a credential is never a blind yes
- 128a8de9 feat(endpoint): a failing command endpoint ends its stream with its exit and a bounded stderr tail, logged on the host, so a stream-json agent that exits at start is no longer a silent eof
- 4c3d3381 feat(run): warn when a sandbox's BROWSER bypasses the opener a brokered login needs, and tell a login with no recorded flow on the desktop, since claude code prints neither cause
- a148383e feat(features): a feature's lifecycle commands run before the sandbox's own in install order, on run, start and the boot hook, so a feature like claude-code can seed its client's state in a per-instance config dir
- 2337643c fix(run): a missing bind source is a file or a dir by its template, not its substituted name, with a sourceKind override, so ${sharedVolumes}/claude/${instance} stays a dir for an instance named web.2
- 1cb22d22 docs(agents): what the claude-code feature showed the docs got wrong: a pasted token's tui needs onboarding seeded, other: deny ran, the brokered login needs the opener, command endpoints run as exec's user, claude's stream-json needs --verbose
- b6821c02 docs(plans): agent feature gaps, what building the claude-code feature showed devsandbox missing, agreed with the user's picks
- f8f9f70a feat(credentials): an oauth record keeps the encoding its refresh is posted in, json for a brokered anthropic login as claude code sends it, so the home renews the token behind the phantom the way the provider takes it; step 2 of agent credentials closed
- db5bcb3d feat(broker): a confirmed brokered login answers a refresh phantom minted into the instance's claim, kept across rebuilds and known to every leak check, so a tool's token file never holds the real refresh token the home renews with
- 8199fe7e feat(broker): a brokered claim's code exchange from the sandbox is redeemed with the host's verifier, confirmed on the home, stored, then answered with the instance's phantom, so claude code's own /login logs the home in without a real token reaching the sandbox
- 67b9dc71 feat(access): a login permission request answered only once or deny, never kept, joined or persisted, one per credential, with a new credential's name picked at the answer, so a brokered login's tokens wait for a person to confirm whose account they are
- d4c9c3be feat(broker): the instance's host rewrites a brokered claim's authorize url to its own pkce challenge and the paste callback, or refuses it, so claude code's login no longer hands the sandbox a code it can redeem through a forwarded localhost callback
- b18bd052 feat(credentials): built-in claims pin the client's own oauth flow in a brokered section, anthropic's claude code login among them, so the opener and the broker read the login they broker as claim data
- 6e135760 docs(plans): agent credentials' brokered login checked against claude code's real login, so a hand-opened link is told apart by the provider's invalid_grant and the confirmation's hold outlasts the client's 30 s
- 0469a613 feat(login): devsandbox login takes the built-in anthropic claim by kind or name with no approval question, shows its terms note and refuses a pasted phantom, so a claude setup-token is the one step to a brokered anthropic credential
- 1ca7e0dd feat(credentials): phantom files are written under an instance's own volumes and bind dirs and still skipped under shared or unplaceable mounts, so an agent reading a token file from a per-instance config dir gets its phantom
- 3953063c fix(run): record the instance's own volumes in state.toml, not its bind specs, so rm and a failed run's rollback delete them and the volume fence keeps other instances off them
- 84a3aeaf feat(credentials): features wire a built-in claim with phantom and ca only, several wirings share one claim and phantom, and built-in versions are recorded approved without a prompt, so claude code and zidane can both use one anthropic credential in a sandbox
- 1f465758 feat(credentials): a built-in anthropic claim checked against claude code's real calls, with bare pass routes on auth hosts for its connectivity probe, so model access is the home's claim rather than each agent feature's
- 179fc961 feat(broker): a claim's auth hosts refuse every request in oauth's error shape and other: deny refuses unscoped routes, so a provider claim fails closed on token endpoints before any grant is brokered
- 8e90d2dc docs(plans): agent credentials corrected against the real clients, step 1 narrowed to anthropic and chatgpt moved beside jwt phantoms, since codex can't use a chatgpt credential before them
- dd251936 feat(gh): map pr review thread replies into pr.write
- ac1a2485 feat(endpoint): a member wakes a stopped instance for a remote endpoint open through the local wake, and a drain ends a pending wake on either path, so a background agent on another machine starts on demand like a local one
- 9db95d08 feat(endpoint): endpoint.open {machine} and `devsandbox endpoint <machine>/<instance>` open a member's endpoint through the user's own daemon, so a gui reaches a remote agent with the call it uses locally
- cedeaf61 feat(fleet): a member serves ENDPOINT streams, direct or routed, for the instances it lends the peer, writing the caller line itself, so an agent can be driven from another member
- 096d35b8 docs(plans): agent credentials agreed, moved to active
- 508aa68b docs(plans): close the drain handoff plan, its rules now in the daemon, helper and credentials decisions and the managed-daemon and fleet-link cases parked
- 5f126408 feat(devsbd): a new helper takes the running one's listeners over devsbd.ctl and the old one finishes its drained hosts' streams as a lame duck, so a helper upgrade no longer drops proxied connections
- 873d4292 feat(serve): a draining daemon keeps bridges with open streams as a lame duck while its successor takes new ones, so a handoff no longer cuts model streams, pushes or endpoint sessions
- cb477d35 feat(broker): permission requests persist in asks.json and a drain releases held calls as pending, so an upgrade or restart no longer loses an open ask
- 78a9f1f0 docs(plans): drain handoff, so upgrades stop cutting model streams, pushes, endpoint sessions and held asks
- 2e83c4e8 feat(endpoint): --listen serves an endpoint on a local unix socket, one stream per connection, since codex's client connects to unix://PATH rather than spawning a transport
- 3d4063e0 feat(endpoints): command endpoints spawn a stdio agent per stream as the instance's user with exec's env, since claude code has no socket server
- e164e8ff feat(endpoints): caller = none skips the caller line, since codex's app-server expects a websocket upgrade as its first bytes
- 701afd25 docs(plans): endpoints for any agent and agent credentials by brokered login, since codex and claude code don't fit a caller line or per-tool logins, and a plain login capture let a sandbox redeem or plant tokens
- b03fe0b4 fix(exec): run instance execs and the helper daemon with umask 022, since dockerd's umask 0 reaches execs under rootless docker and made created files world-writable

</details>

## 0.12.0

Package caches are now per instance by default, so no sandbox can plant code in another's installs, and the daemon keeps a package store of its own so new instances still install npm and crates.io packages warm, placed instances included. GitHub reads are fenced too: under a gh claim, GraphQL and REST answers come back with private repos outside the sandbox's fence removed. Features can declare endpoints that a client reaches with `devsandbox endpoint`, the first step toward background agents. Instances that relied on a shared cache need `scope = "global"` to share it again.

### Added

- **Endpoints: reach an agent inside an instance by name.** A feature declares the in-container unix sockets it serves in `customizations.devsandbox.endpoints`, and `devsandbox endpoint <instance> <endpoint>` pipes stdin and stdout to one, like `ssh -W`, so a client such as zidane can spawn it as its transport. Stdout carries only the endpoint's bytes and errors go to stderr. A stopped instance is started first, and the endpoint opens once its helper is up. `--no-start` fails instead. The endpoint's first line always comes from devsandbox (`{"caller":"user"}`), never the client, so the agent can trust it. `ps --json` lists each instance's endpoints. Local instances only, on unix.

  ```json
  "customizations": { "devsandbox": { "endpoints": { "agent": { "socket": "/run/agent.sock" } } } }
  ```

  ```bash
  devsandbox endpoint web agent
  ```

- **A package cache only the daemon writes.** A sandbox listing an `npm`, `pnpm`, `yarn` or `cargo` cache, at any scope and with or without credential claims, now downloads from the public registries (`registry.npmjs.org`, `registry.yarnpkg.com`, crates.io) through the daemon. The daemon keeps every tarball it fetched itself, so a second instance installs from that store, and no sandbox can write anything to it. npm's and cargo's own integrity checks still apply. Private registries, `go` and `pip` still download directly. With no daemon reachable, installs go direct and uncached instead of failing. The store is capped at 20 GiB by default, least recently used first out:

  ```toml
  # <data-dir>/devsandbox/daemon.config.toml
  [packages]
  max-gib = 40
  ```

- **Placed instances keep a warm cache.** An instance the fleet places on another machine uses that machine's package cache. A miss there asks the member that placed it before going upstream, so the downloads you already have follow the sandbox.

### Changed

- **Package caches are per instance by default.** A shared writable cache let any sandbox plant code that all the others ran, so `caches = ["npm"]` now gives each instance its own cache in `shared-volumes/caches/<instance id>/`. It survives `rebuild`, `rm` deletes it, and `gc` removes one left behind. To share a cache across the config root's sandboxes again, list it with `scope = "global"`. `run` warns about every shared cache each time. An existing instance gets its own, empty cache at its next `rebuild`, and the old shared dirs under `shared-volumes/` stay on disk until you delete them. A sandbox can change the scope of a cache it inherits through `extends`.

  ```toml
  caches = ["cargo", { name = "npm", scope = "global" }]
  ```

- **GitHub reads stay inside the repo fence.** Under a gh claim, GraphQL answers come back with every private repo outside the instance's fence (and everything in it) as `null`. REST search, notifications and received events keep only the fence's and public repos' items, and any other REST answer has other private repos' objects nulled, such as a private fork's pull request head. A `login --broad` credential can no longer read every repo the account can. A search scoped to the fence (`gh search issues --repo o/r`) still uses your token. Other issue, repo and commit searches use it public-only (`gh search issues --owner cli` finds public results), and a search that can't be limited that way runs anonymously, under GitHub's anonymous rate limit. A GraphQL search not scoped to the fence is refused. Counts such as `totalCount` still include what the fence hides, and a secret gist can still be read by its id. Issue types are kept, since an org's issue type names aren't repository data.

- **`gh repo fork` works in a fenced sandbox**, into your own account: the fork lands outside the fence, so writes to it stay refused. Forking into an organization is still refused.

- **`machine add` asks what the machine lends from a checklist.** Placed-work allowances are checked or unchecked in one list that starts from what the machine lends now, so unchecking an allowance turns it off, which typing names could never do. Cancelling stops the add with nothing changed. The `--allow*` flags still only add. A machine add's `note:` and `warning:` lines are colored, so its caveats stand out from its progress.

- **gh's merge queue and `gh stack` work with the gh feature 1.3.3.** `pr.merge` covers `enqueuePullRequest` / `dequeuePullRequest` and stack merges, and `pr.write` covers stack writes, so they are placed on their repo instead of refused.

### Fixed

- **The GitHub repo fence closes more side doors.** Under a gh claim the broker now refuses a compare against another fork (`main...alice:main`, over REST or GraphQL), a pull request whose head is a fork outside the fence, `updatePullRequestBranch` when its head repo is outside the fence, `merge-upstream` from a private parent outside the fence, a mutation that names none of the inputs the fence checks, and `addSubIssue` by URL. All of these could reach a repo past the fence through one inside it. It also refuses JSONP answers, GraphQL sent to any host but `api.github.com` or with a URL query, and an encoded `/` in a path outside `/repos/…`.

- **Busy installs no longer fail with TLS handshake errors.** A sandbox's bridge now holds up to 128 brokered connections at once instead of 48, and frees each slot as soon as its request is served. A cold `pnpm install` used to go past the old limit, and the connections it refused ended in a TLS handshake EOF. Past the limit, a new connection waits up to 5 s for a free slot. If none frees up, a package cache download goes direct and uncached, and any other request gets a `503`.

<details><summary>Commits</summary>

- 9cbbf9e docs(status): close the broker stream capacity plan, its decisions now in helper/decisions.md, and note what a connection past the cap gets
- 5509c99 fix(devsbd): answer a proxied connection only once the host accepts its stream, retrying a busy host, so a refusal reaches the client as a 503 or a direct tunnel instead of a tls handshake eof
- 118d3c3 docs(agents): orchestrator reads and edits decisions.md per step, runs simplify-comments and a reviewer loop, since the why left the code and the implementer can't run git
- ef4a359 fix(bridge): room for 128 broker connections per bridge, released before their stream closes, since a cold pnpm install overran 48 and its refused connections ended in a tls handshake eof
- 050ba92 docs(plans): point active plans at decisions.md entries, since the adrs they cite are gone
- e864e56 docs(plans): delete shipped plans instead of archiving them, since the archive went stale and showed up in every agent's grep while git already keeps the history
- 5bdd63a docs(status): sentry org fence shipped, local dashboard clipboard fallback built
- e0b4b79 docs(status): drop limitations fixed since: release signing ran, stalled pin transfers time out, host clipboard copy
- 535b4ce test(serve): give test daemons the production 15 s call timeout, since 5 s routed calls over two hops timed out on a loaded ci runner
- 52faf4f test(mux): give the stalled-stream keepalive test a 3 s timeout, since a 1 s one tripped on a starved ci runner while still proving pings pass a stalled stream
- e4d50ac fix(site): spell out the sentry org slug in the credentials prompt, since a <slug> placeholder can't be pasted as is
- 24fc11c test(run): give the intercept and placed package cache tests distinct images, since under podman one's rmi -f removed the image the other was building from
- 4d7cb20 fix(broker): build graphql marking on unix only, since it reads the unix-only github type graph and broke the windows build
- 9626118 docs(caches): plan the package cache for go and pip, so those caches start warm like npm and crates.io
- 8248acc chore(ci): point the release signing comment at its decisions.md entry, since the adr it cited is gone
- 6cb651c docs(decisions): close the decisions and comments plan, with entries so living decisions and boundary-only comments stay the rule
- a0d5cab chore(comments): comments only at boundaries, so the why lives in tests, names, module headers and decisions.md instead of going stale next to the code
- f2834c1 docs(agents): comments only at boundaries, since internal comments go stale and stand in for tests and better names
- 3485871 docs(decisions): point every adr citation at its decisions.md entry and delete docs/decisions, so no reader lands on a superseded record
- 7fdc305 docs(decisions): move the cross-cutting adrs into architecture/decisions.md, so the rules every area shares read in one place
- 83ec717 docs(instances): move the area's adrs into a living decisions.md, so its current rules and rejected alternatives read in one place
- 58f6f73 docs(inbox): move the area's adrs into a living decisions.md, so its current rules and rejected alternatives read in one place
- 0d04c05 docs(helper): move the area's adrs into a living decisions.md, so its current rules and rejected alternatives read in one place
- 72c10de docs(dashboard): move the area's adrs into a living decisions.md, so its current rules and rejected alternatives read in one place
- dbc551c docs(daemon): move the area's adrs into a living decisions.md, so its current rules and rejected alternatives read in one place
- 714161b docs(credentials): move the area's adrs into a living decisions.md, so its current rules and rejected alternatives read in one place
- c49ca49 docs(automations): move the area's adrs into a living decisions.md, so its current rules and rejected alternatives read in one place
- fb40bac docs(decisions): plan living per-area decisions files and boundary-only comments, since append-only adrs grew into supersede chains nobody can read as current rules
- b9b4e94 docs(changelog): unreleased notes for everything since 0.11.1, so the next release has its body ready
- 9dd2457 docs(status): say which rest bodies the broker reads, since pull request and fork creation bodies are placed now
- 118c453 docs(broker): close the read fence hardening plan, with an adr so searches outside the fence stay public-only and the judged-low gaps stay on record
- 5014960 chore(comments): drop work-step history from the read fence's comments
- c4e37fd feat(broker): let a fenced sandbox fork an in-fence repo into the user's own account, since the fork lands outside the fence where writes stay refused
- 3a4189e feat(broker): keep an issue's type in graphql answers, since an org's issue type names are metadata the read fence needn't hide
- 05f6cdb feat(broker): send a search outside the repo fence credentialed but public-only, and code search with public repos credentialed, so search keeps working without the anonymous limit
- 3d2bd7e fix(broker): refuse a fenced mutation that sets none of its fence inputs and addSubIssue by url, since a side-door input skipped placement
- e7713bf fix(broker): refuse merge-upstream from a private parent outside the repo fence, since it pulls that parent's branch into an in-fence fork by name
- f8a61d0 fix(broker): place updatePullRequestBranch by its pull request's head repository, since it pushes to a head fork that may be outside the fence
- 18284a6 docs(broker): record the third read fence pass and the judged fixes and relaxations
- 6181b2f fix(broker): keep a received event by its repository's current visibility, since an event's public flag is the repo's visibility when it happened
- c59d499 fix(broker): refuse a pull request whose head names a fork outside the repo fence, since github would pull that fork's private branch into an in-fence repo
- 4467353 fix(broker): send a search with the credential only when its query is scoped to the repo fence, since counts and pagination told whether a word appears in a private repo outside it
- 65397d6 fix(broker): refuse jsonp and non-raw, non-json rest answers under the read fence, since github's callback wrapper got json past the scrub
- 69afdf1 docs(broker): plan the read fence's hardening, since jsonp, search counts and pull request heads still reach private repos outside the fence
- 26d2cb7 docs(broker): close the github read fence plan, with an adr so reads stay fenced on the answer and the parked fork-network gap stays on record
- 8e2a214 fix(broker): null other private repositories' objects in a fenced github claim's json rest answers, since an in-fence route still embeds cross-referencing issues and private forks
- f937f32 fix(broker): refuse a compare against another fork over rest and graphql, since github resolves user:branch to a fork outside the fence through an in-fence repo
- 30ca9b8 fix(broker): refuse an encoded slash in a route variable outside a repo's path and look up every search issue's repository, so a decoded path or a taken-over name can't reach past the fence
- 9d7d19f fix(broker): serve a fenced github claim's graphql and repo-less routes on api.github.com only, with no url query and a json body, since route matching ignores the host and github may read a second document
- c7b92f2 feat(broker): cut github's repo-less rest lists (search, notifications, received events) to the repo fence, so private repos outside it don't reach a sandbox through them
- d1cf5a0 feat(broker): prune github graphql answers to the repo fence, so a broad credential can't read private repos outside an instance's fence over graphql
- e3bb2ed feat(broker): mark every graphql selection set with its type and owning repository, so a response can be pruned to the repo fence
- 0820d51 feat(broker): embed github's graphql type graph with every object type placed against the repo fence, so the read fence can tell which repository a response object belongs to
- b0d3f5e docs(broker): plan a response-side github read fence, since a broad credential's graphql and search reads reach every private repo the account can
- 182cc6d docs(caches): close the package cache plan, with an ADR so the store stays daemon-written
- 129e2c9 fix(caches): no package cache wiring in a build without the helper, since HTTPS_PROXY would name a dead port and break every install
- 01d4667 feat(fleet): a worker fills a placed instance's package misses from the member that placed it, so a sandbox's warm cache follows it to another machine
- 6f306b2 feat(caches): placed instances use their worker's package cache, and an instance with cache hosts keeps its daemon up, so installs don't silently go uncached
- 5db80e6 feat(devsbd): a package cache host with no route is tunneled directly, so a missing daemon leaves installs uncached instead of broken
- a2c6740 feat(caches): npm and crates.io downloads of a sandbox listing the cache go through the daemon's store, claims or not, so a second instance installs from it
- 4bffb45 feat(broker): a package store only the daemon writes, filled from its own upstream fetches, so instances can later share downloads without trusting each other
- d33f118 docs(caches): agree the daemon-owned package cache, so per-instance caches start warm without trusting any sandbox's writes
- 553d151 docs(caches): close the per-instance caches plan, with an ADR so the default isn't relaxed back to sharing
- dd80702 docs(site): the caches example teaches per-instance caches and states the risk of a shared one, so readers don't opt into it blind
- 4f1a127 feat(caches): per-instance caches by default, scope = "global" a warned opt-in, so one sandbox can't plant code in the others' package caches
- 5614acf docs(caches): explore a daemon-observed package cache, so per-instance caches can get warm starts back without trusting a sandbox's writes
- 07b59ca docs(caches): agree per-instance caches, since a shared writable cache lets one sandbox plant code in all the others
- 237197f docs(agents): phase 1 of background agents shipped, with the limits its wake and splice leave
- b92b087 chore(comments): drop endpoint comments that only restated their names
- 7b4bb81 feat(serve): endpoint.open starts a stopped instance and waits for its helper, so a client reaching a background agent needn't start it first
- baafded feat(endpoint): devsandbox endpoint pipes stdio to an instance endpoint, so a client like zidane can spawn it as its transport
- c499fe5 feat(serve): endpoint.open turns a local client's connection into an instance endpoint's stream, with devsandbox writing the caller line so the agent never trusts the client for it
- 9463bc7 feat(devsbd): an ENDPOINT channel the host opens to an in-container unix socket, so the daemon can stream to a feature's agent without a port forward
- ea31387 feat(features): record the endpoints a feature declares on each instance, so the daemon can later open streams to an in-container agent by name
- a87abd3 docs(agents): agree background agents with a rollout, since recon showed no idle stop to hold off and endpoints can carry agent-to-agent reads
- 7076920 test(gh): mirror features/gh 1.3.3, whose claim places the stacks api and async merges on their repo so gh stack stops being refused as scope other
- 4daf0c3 docs(agents): same-profile session reads are opt-in per sandbox config
- df0bff1 docs(agents): end background agents' endpoint streams at the instance's host, since it can read the container anyway and only relays must be blind
- d810413 docs(agents): explore background agents in their instance, driven from zidane's gui through endpoints sealed into the helper
- 69de480 test(gh): mirror features/gh 1.3.2, whose pr.merge takes the merge queue so an agent's enqueuePullRequest is placed on its repo instead of refused unasked
- 9c3b1e3 docs(machine): close the machine add prompts plan, its content now lives in cli-prompts and machines
- 0f69a27 feat(machine): color the note and warning prefixes on stderr like login's, so a machine add's caveats stand out from its progress
- 07706d3 feat(machine): tick what a new machine lends placed work from a checklist, its current allowances checked, since typing nine names from a list was error-prone and could only add
- 27c4154 feat(ask): a checklist prompt, so a question with several answers is ticked from a list instead of typed
- 90fa44a docs(agents): replace the per-file module map with a directory layout and the cross-file rules, since the map went stale with every new module and cost 22 KB of context per session
- b278426 docs(machine): plan the allowance checkbox list and styled notes for machine add

</details>

## 0.11.1

A call a sandbox's config marks as asked now waits for your answer instead of failing, and tags, releases and ref deletions always ask. Sentry credentials reach only the orgs they name, `devsandbox ps` lists instances like the dashboard, and terminal questions are answered from a list. Existing `sentry` credentials need their orgs, with the sentry feature 1.3.0.

### Added

- **Permission requests: an asked scope waits for your answer instead of failing.** A call needing a scope in a sandbox's `access.<kind>.ask` (or one in no scope of an unfenced claim) is now held, up to the claim's `hold` (2 minutes by default), while you answer from the dashboard's modal, the desktop popup or `devsandbox access pending|approve|deny`: `--for once` (the default), `instance` (this instance until its `rm`) or `always` (a rule on the credential in `credentials.toml`, which you can also write by hand). A deny is kept, so a retrying agent is refused at once; `devsandbox access revoke R-…` drops a kept answer or rule. An agent refused while a request is pending can run `devsbd access wait R-…` in the sandbox and retry once it's answered. An instance gets at most three open requests, so volume can't wear you down.

  ```bash
  devsandbox access pending
  devsandbox access approve R-7Q2M9XK4TB0D --for instance
  ```

- **Tags, releases and ref deletions always ask.** With gh's claim, deleting a branch, creating, moving or deleting a tag (REST `git/refs` or GraphQL `createRef`/`updateRef`/`deleteRef`) and publishing a release are asked every time, on each tag or ref, even when the scope allows them (creating or moving a branch isn't): answered once or for this instance on that one target, never always, and no rule opens them. A draft release isn't asked until it's published, so gh's draft-then-publish is one question. Pushes over git aren't asked yet.

### Changed

- **Sentry credentials reach only the orgs they name.** A Sentry token spans every org its account is in; now a `sentry` credential names the orgs sandboxes may use, with `devsandbox login --org <slug>` (repeatable, each checked with the token), and the broker refuses calls naming any other org, by slug or id. The org list sentry gets shows only those orgs, and `access.sentry.orgs` in a sandbox's config narrows it further. A credential naming none has every org call refused, so an existing `sentry` credential needs its orgs: log in a new one under a new name (`devsandbox login sentry-my-org --feature ghcr.io/devsandboxes/features/sentry:1 --org my-org`) or add `orgs = ["my-org"]` to its entry in `credentials.toml`. Needs the sentry feature 1.3.0, which also drops the routes that listed other orgs' projects and app installations.

  ```toml
  [sandbox.web.access.sentry]
  orgs = ["my-org"]
  ```

- **`devsandbox ps` lists sandbox instances, like the dashboard.** One row per instance with its sandbox, status, uptime and CPU/memory (plus PROFILE when one has a profile, MACHINE when machines are registered, their rows included); `-a` adds stopped ones. Services are in `devsandbox services ls`. `ps --json` prints what `status --json` did, so `stats` and `status` are gone, and so are the `containers.list` / `containers.stats` API methods (and the npm package's `stats()` / `status()`; `ps()` returns the snapshot).

  ```bash
  devsandbox ps -a
  ```

- **The dashboard's Detail panel keeps what a build said.** An instance's warnings and notes from its last `run`, `rebuild` or `start` (the identity summary, the GitHub fence, every `warning:`) stay on it and show under its details, next to whether the browser sandbox is on and its GitHub fence. The details lay out in two columns when they fit.

- **Terminal questions are answered from a list.** Every yes/no and menu on a TTY (`login`'s claim review, machine trust, `rm`, the identity question) is a list you pick from, defaulting to the safe answer, so a stray key can't approve. `login` shows a claim as a folded tree of routes and scopes, and asks which login method to use when several work instead of picking one silently.

### Fixed

- **VS Code no longer hands a claimed sandbox your logins when it can avoid it.** `devsandbox vscode` and the dashboard's `o` start `code` without your ssh-agent or git credential helper for an instance with a credential claim, and open it without asking when no other VS Code window could leak them (checked on Linux). Otherwise the dashboard now asks before opening, and `:code` takes `--allow-credential-leak` like the CLI.
- **A misspelled top-level table is an error**: `[sandboxx.web]` used to load
  as an empty config with no warning; now `devsandbox` names the unknown
  table, as it already did for unknown keys inside a sandbox.

<details><summary>Commits</summary>

- f524850 docs(ps): archive the ps-daemon plan, its content now lives in snapshot-and-json
- 60db185 fix(ps): read the daemon's federated snapshot like the dashboard, since a local collection plus per-machine calls skipped the merge's rules and the poll's cached stats
- 3c44075 docs(prompts): close the terminal prompts plan, its content now lives in cli-prompts and the credentials reference
- 29e72e3 feat(prompts): answer every cli yes/no and menu from a list, so machine trust, rm and the identity question read like login's and default to the safe answer
- 506b0c8 feat(login): ask which login method to use on a terminal when several work, since the silent pick hid that a browser or paste login was there
- 0d0d8f5 feat(login): review a claim as a folded tree and answer approve/refuse from a list, so never routes and scopes read at a glance and a stray key can't approve
- f1577df feat(ask): select, fold and review prompts redrawn in place on a tty, so questions can show folded details and take a picked answer instead of a typed y/N
- 5e94871 docs(prompts): plan styled, foldable, pick-from-list tty prompts
- 8d7bdb3 feat(tui): keep a build's warnings and notes on the instance and show them in a two-column detail, since they were lost once the build log scrolled by
- dadaa35 feat(ps): list sandbox instances with their usage like the dashboard, since a raw container listing plus separate stats and status verbs said less with more commands
- f55a539 fix(vscode): start code without the ssh-agent and git credential helper for a claimed instance, and let the dashboard open one anyway like the cli
- 08889c0 feat(broker): ask a person for tags, releases and ref deletions whatever the scope allows, since no rule should publish for them
- d238f50 feat(devsbd): access wait blocks on a permission request, so an agent retries its call once it's answered
- 76a0b0b feat(tui): a modal answers permission requests as they open, and a desktop popup names the command, so a held call needn't time out
- 81a8aa9 feat(access): pending, approve and deny answer permission requests from the terminal
- 8084400 feat(api): list and answer permission requests over access.pending and access.decide, local clients only
- 1f9e5f8 feat(broker): keep this-instance, always and deny answers, so an answered ask isn't asked again
- 88865ed feat(broker): hold an asked call for its permission request instead of refusing it, so an answer lets it through
- f206473 docs(broker): split permission requests into what's built now and what waits on pushes, links and agents
- 4a7c96d feat(sentry): follow features/sentry 1.3.0's org fence, checked end to end, so existing credentials learn they need orgs
- 727f9db feat(login): --org names a sentry credential's orgs, checked with the token, and access ls shows them, since a credential naming none has its org routes refused
- e5b0985 feat(broker): enforce the org fence and cut org lists to it, so a sentry token reaches only the orgs its credential names
- 731ee26 feat(credentials): a claim can fence an org path variable, so a credential and a config can name the orgs it reaches
- 1ca365c docs(sentry): plan the org fence, since the shipped claim's tokens reach every org the account is in
- fc2f518 docs(credentials): record what 0.11.0 shipped with: sentry's claim spans orgs, the broker is http/1.1 only, drains cut broker streams
- 3ca4b57 fix(config): refuse an unknown top-level table, so a typo like [sandboxx] isn't silently ignored
- 3028a4b docs(site): close the site refresh and release plan
</details>

## 0.11.0

Sandboxes can use gh, git and Sentry's CLI without ever holding your tokens: devsandbox's credential broker keeps them on the host and spends them only on what each sandbox's config allows, gh and git only on the sandbox's own repos. Features now update their tools on a schedule, with no rebuild and no sandbox able to swap them, and host git no longer follows anything a sandbox can write. The features gh 1.3.1, zidane 2.1.1 and sentry 1.2.1 need this release.

### Added

- **Sentry's CLI without its token in the sandbox.** The new `ghcr.io/devsandboxes/features/sentry` feature installs Sentry's `sentry` CLI and claims a `sentry` credential. The sandbox gets a phantom `SENTRY_AUTH_TOKEN`, and its calls to `sentry.io` and the region hosts reach devsandbox's credential broker on the host, which checks each against the claim's scopes (issues, events, releases, uploads, alerts, dashboards, …), swaps the phantom for the real token and calls Sentry. Deleting an org, project or team and minting tokens are refused whatever the config. Any feature can claim a credential the same way, in its `customizations.devsandbox.credentials`, either intercepting its hosts or giving the tool a loopback base URL.
- **gh without its token in the sandbox, fenced to the sandbox's repos.** The new `ghcr.io/devsandboxes/features/gh` feature installs the GitHub CLI and claims a `github` credential: gh, git and anything else calling `api.github.com` reach GitHub through devsandbox's credential broker with a phantom token. Calls on the sandbox's own repos (its folders' remotes plus `access.github.repos`) get the real token, scoped per sandbox (`repo.read`, `pr.write`, `pr.merge`, `issues.write`, `git.push`, `releases.write`, `actions.read`, `actions.write`, …); other repos are read anonymously and never written; GraphQL writes are checked by every id they name. Deploy keys, webhooks, runner tokens, secret writes and other routes that would plant access are refused whatever the config. Use it instead of `ghcr.io/devcontainers/features/github-cli`. gh runs from a shared dir the sandboxes mount read-only, kept current by feature updates (below), so no sandbox can swap the gh the others run.

  ```bash
  devsandbox login github --feature ghcr.io/devsandboxes/features/gh:1 --profile work
  ```

- **`devsandbox login` and `devsandbox access approve`.** `login` stores a credential's secret on this host and approves the claim of the feature it's for, which it shows you first. A feature release that changes its claim needs approving again, with `access approve`, which shows what changed, or when `run` asks. `--profile` limits a credential to the sandboxes of those profiles.

  ```bash
  devsandbox login sentry-work --feature ghcr.io/devsandboxes/features/sentry:1 --profile work
  ```

- **`devsandbox login` by device code or browser.** A claim that lists the `device` or `browser` login gets its token by OAuth: `login` shows a code to enter at the provider's page (works on a headless box), or opens the provider's login page and takes the redirect on a loopback port. `--method` picks among the claim's methods, and `--client-id` logs in to your own OAuth app (a GitHub App you made) instead of the feature's, or names the app when the feature ships none: `features/gh` offers GitHub's device flow that way. The token, its refresh token and expiries are kept on the host, and the broker renews the token before it expires (or when the provider rejects it, replaying the call), so tools in the sandbox never see it change. A credential whose renewal is refused is marked broken until you log in again.

  ```bash
  devsandbox login github --method device --client-id Iv1.0123456789abcdef
  ```

- **`devsandbox access ls` and `access revoke`.** `ls` lists this host's credentials: who they're granted to, whether the token is pasted or OAuth and when it expires (never the token), the approved and pending claim versions, and the instances using each, with the version they run and whether it's approved. Versions nothing uses are marked. `revoke` deletes a credential's secret and entry, or with `--version` drops one claim version, showing first which instances lose access.

  ```bash
  devsandbox access ls sentry-work
  devsandbox access revoke sentry-work --version 3f2a1b
  ```

- **GitHub tokens that stay narrow, and a warning before they expire.** `devsandbox login` for a GitHub credential takes fine-grained PATs (`github_pat_…`) and GitHub App user tokens (`ghu_…`) and refuses classic PATs, which reach every repo you can; gh's own OAuth token only with `--broad` (below). `access.github.as` in a sandbox's config picks which kind of token a sandbox takes, within the kinds the credential offers (`as` in `credentials.toml`, `["user"]` by default). `access ls` shows when a credential expires and warns two weeks ahead, and in its last week you get a desktop notice once a day while sandboxes use it.
- **GitHub logins that land on the right token.** For a pasted token, `login` opens GitHub's fine-grained token page prefilled with a name, a description and the permissions the claim's granted scopes need, so you only select the repos; `--owner` prefills the user or org that owns it. Before storing any token, `login` checks it against the provider and says whose it is (`… as alice`), so a work credential can't silently be your personal account. Login pages open in the browser of the credential's profile, where its account is signed in.

  ```bash
  devsandbox login github --feature ghcr.io/devsandboxes/features/gh:1 --owner my-org
  ```

- **`login --broad` for orgs that allow neither a GitHub App nor fine-grained tokens.** It makes a broad credential, which takes gh's own OAuth token (`gho_…`, by gh's device login or pasted), after a confirmation naming its reach: the repo fence still refuses writes outside the sandbox's repos, but GraphQL reads aren't fenced, so a sandbox can read every repo the account can. Narrow tokens stay the default, and a credential is broad or not from its first login.

  ```bash
  devsandbox login github --feature ghcr.io/devsandboxes/features/gh:1 --broad
  ```

- **Feature updates keep tools current with no setup and no rebuild.** A feature can declare updates (`customizations.devsandbox.updates`): a command baked in its image that refreshes a `${sharedVolumes}` dir its sandboxes mount read-only, gh's binary for one. The daemon runs each due update when it starts and then hourly, every 7 days unless the feature or the config's `[updates]` says otherwise, in a throwaway container from the sandbox's features image with only that dir writable: no sandbox can swap the binary the others run, and no feature code runs on the host. A failure is retried after 6 h and posts an Inbox notice; each run's output is in `logs/` next to `state.toml`. `devsandbox update <name>` runs one now, and a version after the name pins or rolls back. An image runs the updates it was built with, so a feature release that moves its updater reaches an image at its next rebuild. Not on Apple's container yet.

  ```toml
  [updates]
  gh = "1d"
  ```

  ```bash
  devsandbox update gh 2.60.0
  ```

- **`run` asks to approve a changed claim.** When a feature release changes a credential claim, `run` on a terminal shows what changed and asks, instead of refusing and sending you to `access approve`; a yes approves it and the run goes on. Off a terminal (`--json`, `-d`, the dashboard, `rebuild`, a machine's run) it still refuses.
- **`access.<kind>` in a sandbox's config** picks the credential a claim takes (`credential`) and narrows what the sandbox may do with it (`scopes`). Edits apply to the next call, no rebuild.

  ```toml
  [sandbox.web.access.sentry]
  credential = "sentry-work"
  scopes = ["releases.write", "uploads"]
  ```

- **Intercept-mode credential claims.** A feature whose claim intercepts its hosts (gh's `api.github.com`, say) now works with the tool as it ships: the sandbox gets `HTTPS_PROXY` pointing at the helper, which hands only the claimed hosts to the broker and dials everything else itself (through the proxy the container already had, if any). The broker's per-host certificates chain to this host's member CA, which `run` installs into the container's system CA bundle (`update-ca-certificates`, `update-ca-trust`, or the bundle itself) and names in `NODE_EXTRA_CA_CERTS`, `DENO_CERT`, `REQUESTS_CA_BUNDLE` and `AWS_CA_BUNDLE`. A new claimed host reissues the CA and reinstalls it in the running sandboxes; a stopped one gets it at `start`. `run` warns when `remoteEnv` or `--env` sets a proxy variable, which would bypass the route.
- **Each folder's remotes are recorded at its first `run`.** Before a folder's first container, `run` reads its git remotes (any host; host paths, `file://` and `ext::` URLs dropped) into `state.toml` and prints the GitHub repos among them: the repos a sandbox's GitHub credential will be fenced to. The record is never re-read, so a remote a sandbox adds or rewrites later never counts, and `rm` keeps it. `access.github.repos` adds repos; `devsandbox access forget <folder> <repo>` drops one (instances take it at their next start or rebuild); `access ls` lists each folder's fence.

  ```bash
  devsandbox access forget ~/src/app someone/planted-repo
  ```

- **The broker enforces the repo fence, git over HTTPS included.** A claim that declares a `fence` gets its credential only on repos in the sandbox's fence: its folders' recorded repos plus `access.<kind>.repos`. Outside the fence a read goes to GitHub without a credential, as a stranger's would (public repos and git dependencies work), marked `devsandbox-fence: outside`; a write or a `git push` is refused before git sends anything, naming `access.<kind>.repos`, and so is an upstream 401, so git never prompts for a password. Claim routes take `{repo}` (`owner/repo`, case-insensitive, `.git` dropped) and a `?service=` style query constraint, so git's fetch and push map to their own scopes.
- **The repo fence follows renamed repos, and an old name can't be taken over.** The first time the broker sees a fenced repo it asks GitHub for its id (following a rename's redirect, only on `api.github.com`) and keeps it in `state.toml`. A renamed repo then works under its old and new names, calls naming the old one are sent to the new one, and `/repositories/{id}` routes work for the fence's repos. Whoever later registers the old name gets nothing: the fence entry stays with the repo it first named.
- **GitHub GraphQL through the broker.** A claim can scope GraphQL: `graphql query` covers every query (they pass under the token's own reach and are never asked), `graphql mutation <name>` one mutation, and its `fence` names the mutation inputs holding a repo or object id (`input.repositoryId`, `input.branch.repositoryNameWithOwner`). The broker reads each `POST /graphql` strictly (one operation, no batches, no duplicate JSON keys, at most 1 MiB, gzip or deflate decoded within that), maps every top-level mutation field to its scope whatever its alias or fragment, and refuses the call when an input names a repo outside the sandbox's fence or an object it can't place. The request goes to GitHub byte for byte as sent.

- **A sandbox with a GitHub git claim can't reach GitHub with your ssh keys.** While a feature claims git hosts, the ssh-agent relay shows the sandbox only the keys its config's new `ssh-keys` names, none by default. A key with `destinations` signs only logins to those hosts, checked against their host keys in this host's `known_hosts` (the client must bind the session, OpenSSH 8.9+). A `signing-only` key signs only git's ssh commit signatures. A key named without destinations works everywhere, GitHub included, and so gets around the repo fence. Refusals land in the instance's Inbox. An instance with such a claim never gets the agent by bind mount.

  ```toml
  [sandbox.web]
  ssh-keys = [
    { key = "SHA256:Xq3…", destinations = ["gitlab.example.com"] },
    { key = "ssh-ed25519 AAAA… me@laptop", signing-only = true },
  ]
  ```

- **git in the sandbox goes through the broker for a git-host claim.** Remotes stay `https://github.com/` URLs (gh still finds its repo), and `git@github.com:` / `ssh://git@github.com/` remotes are rewritten to them. git reaches GitHub on a proxy port of its own with the member CA trusted, and devsandbox's credential helper hands it the phantom, so the broker adds the real token. Your `store`/`cache` helpers never see it. The settings are git's command-scope env (`GIT_CONFIG_*`, which a config's own entries are kept ahead of), plus a copy in `/etc/gitconfig` for tools that clear the env. At `run` (again after the lifecycle commands) and `start`, devsandbox warns of what would still send git around the broker: a dotfile's proxy or CA bundle for GitHub, `GIT_SSL_*` or a `NO_PROXY` covering GitHub, a remote left on ssh, or ssh commit signing with no `signing-only` key.
- **git-lfs through the broker.** A git-host claim that pins `lfs` (`{ "hosts": ["github.com"], "upload": "git.push" }`) has its LFS batch answers rewritten: each transfer points at a loopback port in the sandbox, and the broker sends it on to the storage host with the credentials the answer carried, so neither those nor the token ever reach the sandbox. A batch is a read or a write by its `operation`: outside the repo fence public LFS objects download without a credential and uploads are refused; an upload needs the claim's `upload` scope.
- **`devsandbox vscode` asks before handing a sandbox your logins.** VS Code's attach gives the sandbox your host's git credentials and whole ssh-agent, so `vscode` (and the dashboard's `o`) refuses an instance with a credential claim; `--allow-credential-leak` opens it anyway, with a warning.
- **`access.log`**, next to `state.toml`: one JSON line per call a sandbox made through the broker (instance, credential, route, scope, verdict, status), never a token.

### Changed

- **A sandbox can no longer see a config.** `run` refuses a bind, read-only too, that covers a config root (any config an instance was created from), a whole `shared-volumes/` dir, or another instance's worktree or per-instance volume. A config that sits inside its own `folder` (`folder = "."`) no longer runs: move it beside the repo. A sandbox that needs config files binds them read-only, one bind each. `run` also warns when a privileged sandbox, or one bound to the container runtime's socket or the desktop's display or session sockets, runs on a host that holds credentials.
- **Host git never follows what a sandbox can write.** A sandbox can write its checkout's `.git`, so host git (worktree add, fetch, fleet code transfer) refuses a git dir that points elsewhere (a planted `gitdir:` or `commondir`, symlinked refs, objects, index or reflog), fetches `origin` only from the URL trusted at its first fetch, and leaves your filter drivers, git-lfs included, inert. Changed a repo's origin yourself? `devsandbox trust-origin <folder>` trusts the new URL. LFS files in host-made worktrees are pointers until `git lfs pull` in the sandbox, and a repo layout git didn't make (`--separate-git-dir`, symlinked `objects/`) is refused.

  ```bash
  devsandbox trust-origin ~/src/app
  ```

- **Refusals for what isn't built yet say so**, ending in "not supported yet! open an issue in https://github.com/Nemikolh/devsandboxes" instead of naming internal plan steps.
- **The docs site covers the credential broker and feature updates.** A credentials example replaces the ssh-and-git-push one, the babysit-a-PR example is gone, agent prompts are a copy button with nothing to fill in, and the config reference is condensed to what each property needs.

### Fixed

- **A `run` refused for an unapproved claim is rolled back**, so running again is a plain `run` instead of leaving a dead instance beside a new one.
- **`rm` deletes the per-instance bind dirs devsandbox created.** A later instance reusing the id inherited them, with whatever the old one stored there (the zidane feature's tokens, say).
- **Copying `worktree-include` files no longer follows a symlinked dir**, which a sandbox could swap in to have the host read a host file into the worktree or write outside it.
- **A helper install that failed once is retried** by the daemon each time the instance's container shows up running, instead of leaving it without notifications for good. `inspect` shows why the helper is unavailable, and bridge failures, an unreadable `state.toml` and notifications that couldn't be stored go to `serve.log`, once per reason.

<details><summary>Commits</summary>

- 0709b75 fix(update): write the image label's $ as \u0024, since podman expands it and lost the shared dir
- 4283a0d docs(serve): instances with credential claims hold the daemon, and drop the stale ctrl-d limitation
- dcae3ea docs(site): bring every page up to the credential broker and feature updates
- d35ce80 docs(config): condense the config reference to what each property needs, checked against the code
- 4236f2e docs(site): agent prompts are a copy button with nothing to fill in, the agent works the specifics out
- 1e8f9bb docs(site): a credentials example replaces ssh and git push, and the babysit example goes until a k8s page replaces it
- c159cdb docs(site): plan the site refresh and the 0.11.0 release
- fa68c3d docs(features): close the read-only update mounts plan
- b58ee3f docs(gh): the feature's update and bin dir mount shipped, its version is 1.3.1
- 6a28a40 test(features): mirror the gh and sentry patch releases
- 82e44db fix(features): an update's mount is read-only because the update declares it, since the feature schema can't say readonly
- 2bd0e82 docs(features): plan read-only update mounts by declaration, the feature schema has no readonly
- 470a003 docs(features): close the sentry and update fixes plan, image-declared updates as an adr
- a813698 test(sentry): follow the feature to sentry's new cli through intercept mode, keeping base-url mode covered by its own fixture
- e64d152 fix(update): run the updates an image was built with, so a feature release that moves its updater can't break older images
- df0aa01 fix(run): roll back a run refused for an unapproved claim, so running again doesn't leave a dead instance beside a new one
- 0c802c8 docs(features): plan sentry's new cli, rolling back unapproved runs and updates from the image's label
- bcafd40 docs(features): close the zidane and sentry updates plan
- 6def2bd test(sentry): mirror the sentry feature declaring its own update and read-only bin mount
- 3d283f2 docs(features): plan zidane and sentry updates so no sandbox can swap a shared binary
- 4b56554 docs(features): close the feature updates plan, running updates in the feature's image as an adr
- b8bda61 test(gh): mirror the gh feature declaring its own update and read-only bin mount
- c1d7cd7 feat(run): ask to approve a changed credential claim on a terminal instead of sending the user to access approve
- 5baa06e feat(serve): run due feature updates at start and hourly, so tools stay current with zero setup
- 59992d3 feat(update): run a feature's update in its own image with only its shared dir writable, so tools refresh without host code
- 85f8702 feat(features): read a feature's declared updates and the config's intervals, the data the update runner needs
- 39ce272 docs(features): plan feature updates so tools stay current with no setup and no sandbox can swap them
- e677216 test(serve): wait out the races in two flaky tests
- 08af4d1 docs(credentials): close the github login plan, the broad opt-in decision as an adr
- 9ac9e6f feat(login): accept gh's broad oauth token behind an explicit --broad opt-in, for orgs where neither an app nor a fine-grained pat is possible
- 8b8bc94 feat(login): open login pages in the credential's profile browser, where its account is signed in
- 3357148 feat(login): check the token against the claim's check before storing it and say whose it is, so a work credential can't silently be the personal account
- 406c817 feat(login): open the claim's token page prefilled with its permissions, so a narrow pat isn't hand-picked
- 1f66463 docs(credentials): plan github login for orgs that can't install an app
- 036c3af fix(credentials): refusals name what's unsupported and where to ask, not internal plan steps
- 76b72da docs(credentials): park github app installation tokens, most users can't install an app in their org
- adc3666 docs(status): gh, git and sentry-cli are brokered locally; the fleet half is next
- 71bf2c8 feat(login): let the home bring its own oauth app when a claim names none
- c52b701 feat(gh): the github claim features/gh ships, held to what gh actually calls
- 960136a feat(broker): read graphql strictly and fence mutations by their input ids
- 16a5892 feat(broker): pin the fence to github repo ids and take only narrow user tokens
- d3a9445 test(git): clone and push through the broker end to end
- f5a66e5 feat(broker): carry git lfs transfers through loopback handles
- 3e12730 feat(run): route a git-host claim's git through the broker on its own proxy port
- 06459ab feat(broker): enforce the repo fence and recognize git smart http
- 64795a3 feat(ssh-agent): filter the relayed agent's keys under a git-host claim
- cebfd9f feat(run): record each folder's remotes at its first run as the repo fence
- 80516f1 feat(run): wire intercept claims with the proxy env and the member ca trusted
- 4d17976 feat(broker): terminate tls for intercepted hosts with the member ca's leaf
- ef5f203 feat(devsbd): proxy ports that send claimed hosts to the broker and dial the rest
- d98fd51 feat(credentials): a per-member ca that mints leaves only for intercepted hosts
- a1e1d21 feat(access): list and revoke the home's credentials
- 188a517 feat(broker): renew oauth tokens behind the phantom
- c90362b feat(login): log in by oauth device flow or browser with pkce
- 796e648 test(broker): prove sentry-cli uploads through the broker with no token in the sandbox
- a609f11 feat(broker): swap phantoms for the home's credential under per-call policy
- ae5609a feat(run): refuse binds that reach a config root or another instance's paths
- 1281442 feat(run): wire features' credential claims into instances
- 1e297a9 feat(devsbd): carry broker connections from loopback listeners over the bridge
- 154a7fa feat(credentials): keep credentials on the home with login by paste and access approve
- 5888fa4 feat(broker): call upstreams over rustls, refusing private addresses on the dialed ip
- 37db843 feat(credentials): read the credential claims features declare and version them
- 48198da feat(broker): parse requests strictly and redact the injected token as it streams
- 196cc2d docs(credentials): agree the broker, gh/sentry and git-gateway plans and start building them
- e8532e0 docs(credentials): fold the client-behavior spike into the plans
- a025402 docs(credentials): settle the questions blocking each plan's first step
- 8e0bbff docs(git): close the host-side hardening plan with adr 0057
- a9a8a92 fix(worktree): copy worktree-include files without following symlinked dirs
- f202257 fix(rm): delete the per-instance bind dirs devsandbox created
- a83d5a4 fix(git): make the user's filter drivers inert in host git
- 49ae1fe fix(git): fetch origin only from the url trusted on first use
- 3eeb23e fix(git): refuse git dirs a sandbox redirected at other host repos or files
- e0df527 docs(plans): plan the host-side hardening fixes found by the credentials review
- 67c6b57 docs(credentials): review rounds 5-12, final reconciliation and next steps
- 1e98421 docs(credentials): drop the superseded cli-proxy plan and harden the plans through review rounds 1-4
- 1a98a09 docs(credentials): split the credentials exploration into broker, gh/sentry, git and agent plans
- 88b83e2 docs(site): repo fence, lifetimes, ca trust and one clone per instance in the credentials exploration
- 8942f49 docs(site): explore brokering credentials so sandboxes never hold them
- ed21f04 fix(serve): retry the helper install for a running instance recorded without one, once per appearance, since one failed install cut it off from notifications for good
- 6ad9a5c feat(devsbd): record why the helper install failed on the instance and show it in inspect, since the note only reached one command's stderr
- 6af31e9 feat(serve): log bridge failures, unreadable state and unstored notifications to serve.log, once per reason, so a stuck outbox leaves a trace

</details>

## 0.10.0

A config can now belong to the whole fleet and keep running on an always-on server while the host it was written on is off. Links a sandbox opens land in your desktop browser, picked per profile. Sandboxes and services get NVIDIA GPUs from `hostRequirements.gpu`, and placement sends them to a machine that lends one. Members run the build the fleet's authority pins.

### Added

- **A config every machine runs.** On the fleet's authority (the host of its first `machine add`), a `run`, `rebuild` or `start` signs the config's next version when it changed and sends it to every machine, which installs its own copy. Machines keep the latest signed version while the authority is offline and build only from an exact copy of it, so a copy edited in place is refused and restored. The verb's output names any machine that didn't get it, and running the verb again retries those. A `run box/<sandbox>` from the authority also brings the sandbox's repos to `box`, uncommitted work included.

  ```bash
  devsandbox machine add box --control-plane   # on the authority, signs its configs for box
  devsandbox run web                           # on the authority, signs a changed config and sends it
  devsandbox run box/web                       # from the laptop, even with the authority off
  ```

- **A laptop can drive a server.** A laptop joining with `devsandbox machine add box` gets its join proposed to the authority, which approves it with `devsandbox machine approve <id>`. A host with no container runtime is a clean driver. The dashboard says `no runtime`, nothing is placed on it, and a bare `run <sandbox>` goes to the machine that runs it.
- **Links opened in a sandbox open on your desktop.** `xdg-open`, `$BROWSER`, `webbrowser`, Node's `open` and CLI logins open `http(s)` URLs in the host's browser. A `localhost` URL or OAuth callback gets a port forward first (marked `(open)` in the Ports tab, stopped after 10 minutes idle), so dev servers and `gh auth login` work. A link opens on the host that last attached to the instance with a terminal, so a server sandbox you `exec` into from your laptop opens on the laptop. The dashboard's status line says what happened to each link, and `devsbd open <url>` does the same from scripts.
- **Profiles** pick that browser. Declare them in the config, list the ones a sandbox allows, choose one at `run` and switch it any time without a restart. Each host maps profiles to browsers in its own `profiles.toml` next to `state.toml`. `ps`, `inspect` and the dashboard show an instance's profile and flag one its sandbox no longer allows.

  ```toml
  [profiles.work]
  [profiles.personal]

  [sandbox.web]
  folder = "../web"
  image = "node:22"
  profiles = ["work", "personal"]
  ```

  ```toml
  # ~/.local/share/devsandbox/profiles.toml
  [work]
  open = ["google-chrome", "--profile-directory=Profile 2"]
  ```

  ```bash
  devsandbox run web --profile personal
  devsandbox profile web work       # or P / :profile in the dashboard
  ```

- **GPUs.** `hostRequirements.gpu = true` on a sandbox or a service gives its container every NVIDIA GPU (docker's `--gpus all` with the `nvidia` runtime, else the CDI spec on docker or podman). When none is usable, `run` stops before building, and `"optional"` warns and runs without. `run --place` puts a sandbox that requires a GPU only on a machine that lends one, and prefers one for an optional GPU.

  ```toml
  [sandbox.ml]
  folder = "../ml"
  image = "pytorch/pytorch"
  hostRequirements.gpu = true
  ```

- **`devsandbox machine allow`** sets what work placed on this host may use, instead of editing `[allow]` in `member.toml`. Only the host itself can. `machine add` asks the machine what to lend over your ssh session, or takes `--allow`, `--allow-bind` and `--allow-local-env`.

  ```bash
  devsandbox machine allow --gpus on --bind-add ~/datasets
  devsandbox machine add box --allow gpus --allow-bind /srv/data
  ```

- **Members run the build the authority pins.** The authority signs its build into the membership log, and members download that release and check its sha256 before running it (a source build only with `dev-builds = true` in `member.toml` or `full` trust), so a compromised control plane can't push code. `machine ls` shows a machine behind the pin and why. `devsandbox machine upgrade <m>` copies this build over a machine's over ssh, for the control plane the authority no longer follows.
- **Sessions in the dashboard.** An instance's helper sessions show as rows under it. `a` or `enter` attaches, `K` ends one, and `a` on the instance picks a detached one. `devsandbox exec web --end <id>` ends a session from the CLI. A terminal over a fleet link to an instance with a non-root user is now a session too, so a dropped link no longer ends it.
- **A warning when a nested docker can't work from a shell.** On rootless docker with runc before 1.4.1, `exec`'d processes land outside the container's cgroup, so a docker-in-docker `dockerd` started from a shell fails. `run`, `start` and `inspect` now say so. Upgrade the host's runc.

### Changed

- **The fleet's hub is now its control plane**, the Kubernetes name for the role. It is `control_plane = "self" | "<name>"` in `member.toml`, `devsandbox machine control-plane <m>` moves it, `machine add --control-plane` picks it for a new fleet, and the API and `index.d.ts` call it `control_plane`.
- **`machine add` picks no config roots** (`--config` is gone). A machine's roots are the ones its daemon lists, kept live as it installs signed copies. A command on a machine with no root given uses its signed copy, else its `~/.devsandboxes`.
- **The docs site is much shorter.** Machines moved to `/docs/machines`, the basics are on the quick start, the two services examples are one `/examples/services` page, and the Features and VS Code examples are gone (their content lives in the quick start, the devcontainer port guide and the dashboard tour).

### Fixed

- **Ctrl-D in the dashboard no longer removes an instance.** One-key actions ignored modifiers, so Ctrl-D (a shell habit, or the EOF a closing terminal sends) counted as `d`, and Alt-Y answered a confirm. Letters and symbols now fire bare or with Shift only. Ctrl-C and Ctrl-] keep working, and a focused terminal still gets every Ctrl key.
- **A pipeline whose command starts the daemon no longer hangs.** The daemon kept any fd the CLI had inherited, so `devsandbox … | cat` could wait forever on a pipe the daemon held. It now starts with only its own stdio.
- **`devsandbox exec web zidane` from a terminal gets a terminal.** A command given to `exec` ran without `-i -t` unless asked, so a TUI drew at 80x24, saw no input and left its terminal replies on screen. From a terminal it now gets `-i -t` and a resumable session, and piped stdio stays plain.
- **The dashboard shows a fleet config's sandboxes once**, with every host's instances under one group, instead of again per machine. The instances detail panel grows to fit, so the drift line no longer falls off.
- **Service networks no longer break DNS on rootless docker.** A new service network covering a host route, gateway or nameserver is recreated on a free `/24` of `10.200.0.0/16`, with a warning. `devsandbox gc` now removes unused service networks on docker too.
- **Caches, shell history, `${sharedVolumes}` mounts and `worktree-link` no longer keep a sandbox home** under `run --place`. A placed instance starts them empty on the worker, and a "not placed" note lists each tie once.
- **Upgrading the authority first no longer locks it out** of an older control plane or silently downgrades it.
- **Attaching without an id takes an attached session too**, and a session's creator sees the program's first output.
- **A machine's root removed there leaves the dashboard** without a daemon restart, and a root that errors no longer sticks as a permanent error.

<details><summary>Commits</summary>

- ec10147 docs(site): cover sessions, the driver laptop, ctrl chords and gpus, merge the services examples, drop the features and vscode ones and cut the docs by 40%
- 1d17cda docs(agents): list the profile, rename, vscode, status and fleet-link command files
- b3929a2 chore(comments): drop machine add's roots claim and history wording from machine.rs
- 2fc8199 docs(plans): move parked and proposed plans to explore and mark fleet planned, so active holds only agreed work
- 4026122 docs(cli): list profile, machine allow/control-plane/approve, exec sessions and controlPlane where the reference and cli skill still lacked them
- ac68b55 fix(serve): start the lazy daemon with every fd above stdio close-on-exec, so a pipeline whose command starts it no longer hangs on a pipe the daemon inherited
- 2ad5bcc fix(tui): fire one-key actions only bare or with shift, so ctrl-d out of shell habit or a closing pty's eof no longer removes the instance under the cursor
- 83a6ee8 docs(status): park terminal replies echoed after exec returns, since nothing flushes pending tty input
- cf69da4 docs(site): cover profiles, links, gpus, lending, control plane and pinned builds, move machines to /docs/machines, and trim docs, examples and architecture to what a reader skims
- 5f9ad03 docs(machines): a machine verb runs over an api stream on the link, not an ssh of its own
- 8a44299 docs(cli): exec's help says a command from a terminal gets -i -t, machine roots' help drops add picking roots, and the control-plane plan marks the rename shipped
- b717513 fix(fleet): list a sandbox's tie once even when repeated apart, and show ${instance} paths as <instance>, so not-placed notes don't repeat or name a literal instance dir
- aba5e49 docs(status): record the hand-run gpu check on docker cdi and what is still unverified
- 9ce5bcd docs(gpus): close the gpu plan: adrs for spec-compatible gpus and lent-gpu placement, follow-ups parked
- c308945 feat(machine): ask at machine add what the target lends, applied over its own ssh session
- 855d759 feat(machine): set worker allowances with machine allow so a gui can lend gpus without hand-editing member.toml
- 2c25b8b feat(fleet): let required-gpu sandboxes be placed now that placement filters for a lent gpu
- 58f8e67 feat(fleet): place gpu sandboxes only where a gpu is lent, preferring them for optional gpus
- 7663a16 feat(capacity): report a host's usable gpu and whether it lends it, for gpu-aware placement
- 91aebf5 feat(services): give services gpus from hostRequirements.gpu so a gpu-backed service (ollama) needs no runArgs
- 7002091 docs(site): list hostRequirements.gpu as implemented in the devcontainer port guide
- 6951613 feat(run): give sandboxes gpus from hostRequirements.gpu, refusing a required one that can't be had
- 06bf906 feat(runtime): detect nvidia gpu support per runtime so run can pick --gpus or cdi flags
- 92354f0 docs(agents): add a simplify-comments skill so future changes keep comments to why and contracts
- c121bc0 feat(config): type hostRequirements so gpu requests can be acted on per the devcontainer spec
- 67aa955 chore(comments): drop stylesheet title comments the header block repeats, restore the Drill open prop doc
- 8335517 chore(comments): drop the site stylesheets' section banners and the last as-ever phrases
- 815e9f4 docs(gpus): agree the gpu plan: spec-compatible hostRequirements.gpu, refusal when required, placement onto lending workers
- 8f42200 chore(comments): cut the last as-before history phrases
- b2eabfa chore(comments): cut stale parser history and doc restatements from long doc blocks
- 1e81723 chore(comments): restore fixture and field contracts round five flagged
- b8fc877 chore(comments): drop the last narration and history captions round four found
- 54e6bc5 chore(comments): restore fixture and contract comments and cut change-history wording
- 3dc93e7 chore(comments): restore the contracts round two flagged and drop the last restatements
- e2a0740 chore(comments): bring back the why and contract comments the first pass dropped, and drop the restatements it missed
- addf8c4 chore(comments): drop comments that restate the code, since they rot and bury the ones that explain why
- 457292d chore(toolchain): install clippy so agents can run it as a check
- e4d5939 docs(plans): close resumable-exec
- 9200a98 fix(exec): attach without an id takes an attached session too
- 8233ee1 fix(devsbd): a session's creator sees the program's first output
- 1b8efda feat(fleet): resumable link terminals for a non-root helper
- b7dcb02 feat(exec): end a session with --end
- 2daf452 feat(tui): show helper sessions as rows under an instance
- 781f895 docs(plans): break resumable-exec's remaining work into steps
- 1fe5add feat(tui): attach to a detached session with a
- b70711f docs(fleet): record the authority pinning the fleet's build as ADR 0053 and archive its plan, now that every step has landed
- 62dbd40 feat(machine): show a link behind the pinned build on both ends and why the authority skipped a pin, so a host that can't follow is visible instead of silently diverging
- c2bbb2a feat(fleet): members follow the authority's pinned build hop by hop and check its sha256 before running it, so a compromised control plane can no longer push arbitrary code and a host that can't follow stays linked
- da38bf6 feat(fleet): the authority pins its build in the membership log, so members get a signed, persisted reference to follow instead of trusting the control plane's hello
- 770e9be feat(machine): add machine upgrade, so the authority's new build can reach the control plane without a manual copy now that the authority no longer follows it
- 1f19141 fix(fleet): the authority follows no one, so upgrading it first no longer locks it out of an older control plane or silently downgrades it
- 53ba916 chore(ci): run the zidane extensions' bun tests, typechecking alone missed the cargo-timeouts redirection bug
- c886a06 fix(zidane): keep 2>&1-style redirections whole so the cargo-timeouts block suggests a runnable command
- 4599dfb chore(zidane): track the agent extensions and typecheck them in ci so they stop drifting from the zidane api
- 620b405 docs(fleet): agree the authority pins the fleet's build as a log entry by sha256, after review showed a standalone statement could be replayed and a published control plane silently downgrades the authority
- 9548e21 docs(tui): record grouping by signed config root as a decision and archive its plan, now that both steps landed
- 92a9895 fix(tui): group the instances tree by config root instead of machine, so a signed config shared by the fleet shows each sandbox once
- afabdb7 feat(snapshot): tag rows with the signed config root they come from, so hosts running one mesh config can tell its rows apart from a same-named local root
- 06512bb docs(fleet): explore letting the authority sign the fleet's build, so a newer authority isn't locked out by an older control plane
- fe9eb5a fix(exec): give a command run from a terminal -i -t (and so a session) when neither flag is given, so a tui like zidane gets its size, input and mouse instead of a pipe
- 33970ea docs(plans): explore splitting the devsandbox crate, since one crate's single-threaded front-end and codegen dominate build time
- 692291f fix(tui): grow the instances detail panel to fit its lines, so the drift line no longer falls off below the sessions and profile lines
- fa5f00d refactor(fleet): hub → control plane; kubernetes map and plans
- d86eba0 fix(machines): relist a machine's roots when its daemon says they moved, so a root whose last instance was removed there leaves the dashboard without a daemon restart
- 0688412 docs(machines): close the machine-roots plan, noting that a machine with several roots and no default can't be given one
- 5a90d15 feat(machines): pick a machine's signed copy, else its ~/.devsandboxes, as the root a command uses when none is given, now listed roots come in sorted order (plan machine-roots step 3)
- 24dc7f4 refactor(machines): take a machine's roots only from its listing, with its member.toml roots and saved across a hub restart, now nothing records them at add (plan machine-roots step 2)
- aa15d15 fix(fleet): re-send an unchanged config only to the machines its last push missed, and say a machine wasn't reached apart from one whose install failed, so the authority's everyday verbs no longer wait on every link or misreport down ones
- 6530ca3 fix(fleet): refuse a peer's build from a root that carries a signed config's name but isn't its copy, and say when a sandbox is in several roots of one machine, so a laptop can't build a stale local config on a member by picking the wrong root
- e721513 refactor(machines): stop picking and recording roots at machine add, a pre-fleet model: a machine's roots are what its daemon lists (plan machine-roots step 1)
- 46f46c5 fix(fleet): repair a signed config's copy from its stored bundle when it fails verification and clear what an install's bundled dirs don't list, so one edit or stray file from a sandbox can't block a config until the authority is back
- bb9d8f7 docs(fleet): close the fleet-driver plan now a laptop can join and drive a server end to end
- 4d91da7 feat(fleet): treat a host with no container runtime as a driver, so a laptop without docker shows no runtime errors, isn't placed on and doesn't offer copies it can't run (plan fleet-driver step 4)
- 937ab3f feat(fleet): bring a signed copy's folders from the authority's checkouts on its run, so a sandbox runs on a member without cloning its repos there by hand (plan fleet-driver step 3)
- e954f59 feat(fleet): let a member take a signed copy's folders from the authority only, and say what's missing when a copy's folder isn't there (plan fleet-driver step 3, member side)
- 8041e16 feat(machines): sign the authority's configs at machine add, so a new member has them from its first link-up without a verb on the authority first (plan fleet-driver step 2)
- 1b09465 fix(machines): have the signer propose a joining host's introduction, so a laptop joining the hub reaches the authority for approval instead of staying capped (plan fleet-driver step 1)
- f2b31f0 docs(changelog): notes for the next release
- 6c94e8a docs(site): finish the signed-config setup steps with a matching release everywhere, box as hub, serve install, files only commands reach, empty shared volumes and how to retry a machine that missed the config
- c135e02 fix(machines): skip a machine's listed roots that answer an error and write live roots into the snapshot store under the links lock, so a dead root no longer leaves a permanent error and a new copy's snapshots aren't dropped by a racing reload
- ecd268c fix(fleet): refuse building from the signed-config store outside a copy and migrating a copy in place, and say the entry check doesn't stop a writer racing the build, so admission claims only what it enforces
- e321422 fix(fleet): don't say configs aren't signed on a member driving a config the authority already signs, since that note is for a wrong setup order and read as a failure on the main flow
- 9f1236e fix(fleet): count a machine whose config install failed as missed, retry a due install on any sync, and re-send an unchanged config on the authority's verbs, so a clean signing note means the machine has it and re-running the verb is the retry
- 20a6449 docs(fleet): close the mesh config plan, recording in ADR 0049 that the authority's signature is a signed root's config authority, and parking the open calls so the rules live in the fleet docs and status instead of a finished plan
- 3a76583 feat(machines): keep each machine's roots live from its roots.list at link-up and after every sync with it, so a signed config a machine installs after it was added is listed, watched and runnable without adding it again
- acb000d fix(fleet): write stored config bundles atomically under unique names, replace a damaged one, and drop one that won't install to pull it again, so a bad bundle on disk can no longer block a config for good
- 3ef7fb9 fix(fleet): refuse a signed config's copy with a file or .git added inside a bundled build context or local feature, since a build would copy it in though nothing signed it
- b891969 fix(fleet): check a signed config's copy at the entry of every command that builds from it, so dispatcher children, autostart and the in-process fallback can't build a copy a container edited
- dd42577 feat(fleet): say in a verb's output what signing its config did, which machines the push missed, and when this host isn't the fleet's authority, so a wrong setup order or a machine left without the config shows up before the authority goes offline
- c0054f7 fix(fleet): install a pushed config before answering the sync and before sending the log on, so a push that reached a machine left the config there and a verb aimed at it right after signing isn't refused as not here yet
- a7897a6 docs(plans): park GPU, isolation-level and sandbawks ideas, so the overlap with sandbawks is on record before fleet steps 13-14 build placement and checkpoints
- 34e60f7 feat(fleet): run laptop-driven verbs on a member's signed config copy and refuse them while the copy isn't the log's head, so a request can only ever build what the authority signed, even after a container edited the copy
- a0aff4a feat(fleet): pull and install each newly signed config from the peer that brought the log, on sync and at every link-up, so a member keeps the latest signed config even when the authority went offline right after signing
- e5aa4e1 feat(fleet): install a signed config's bundle only when it hashes to the log's head, updating one copy per root in place, and serve stored bundles to peers, so any member can hand on the version it holds while the authority is offline
- 8d00d1b feat(fleet): sign the bound local config root when the authority aims a verb at another machine, since driving the box is the main way a config reaches the mesh
- 29c854a feat(fleet): bind a signed config name to the first root it came from, so two roots sharing a directory name can't take turns bumping each other's version
- 0aef234 feat(fleet): sign a config's structure and the files it references, and keep that bundle, so notes and logs in the root no longer bump versions or ship, a broken config is never signed, and the signed version can be served after the root changes
- a7545c1 refactor(fleet): log config signing instead of notifying the verb's client, since the note only announced a side effect and every client had to render it
- 5a100c9 docs(plans): plan mesh config, so a signed config runs on every member while its authority is offline
- 2e55b03 fix(fleet): accept shared-volumes binds and worktree-link on workers, guard host-side writes
- da7fb77 docs(agents): commit finished changes unasked, subagents only when briefed
- 6fe9c56 feat(fleet): sign a config root's version from the authority's verbs
- e8a8d28 fix(fleet): accept persist-shell-history on workers so it no longer ties a sandbox home
- 49a94a7 fix(fleet): accept caches on workers so they no longer tie a sandbox home
- fe06f7c docs(plans): archive open routing now that all six steps shipped, moving its open questions to parked and its limits (container-chosen host ports, unrecognized loopback spellings, in-memory attach records, remote open forwards outliving their instance) to status
- ea9c625 fix(open): never open a url whose own localhost port didn't forward, parse hosts as browsers do, refuse control characters, keep open forwards off configured forwards' ports, stop routing to a member whose attach expired, and record attaches for terminals only on connections that don't hold the daemon, so a sandbox's url can't reach the host's own services or leak a token and scripts don't take the user's opens
- 498e7f3 feat(open): push opens.done for every open, opened, refused or failed, and show it on the dashboard's status line, so a url that didn't open (or opened without its callback forward) says why where the user looks instead of only in serve.log
- 168e581 feat(forwards): make open forwards into another machine's instance for a delivered url, owned by the opening host and stopped when idle or when the machine goes, so a localhost link or oauth callback from a server sandbox works on the laptop that opens it
- 6b3aded feat(open): send a container's url to the member that last attached to its instance with open.deliver, which opens it only for an instance it attached to itself in the last 10 min and maps the profile name with its own profiles.toml, so a server sandbox attached from the laptop opens on the laptop and no member can drive another's desktop
- 8c9a47c feat(serve): record each instance's latest attach (local exec, vscode, a fleet pty stream's proven origin) and this host's own attaches to other machines' instances, so an open can go to the member whose user is at the instance and that member can check it asked for it
- 1c06061 test(machines): retry the repeated hub proposal in the_hub_role_moves_and_back like the first, since the link redialed after the role move may still cycle once and fail it under a loaded suite
- b70d004 feat(open): forward a url's localhost port and its oauth callback port before opening it, rewriting the url when the port moved, so a dev server link or a gh auth login style callback from a sandbox reaches the container instead of the host's own localhost
- d8dc58c feat(forwards): add open forwards, made for a url's loopback port, reusing any forward of that instance port, never saved and stopped after 10 min idle or when the instance stops, so the opener can make a container's localhost url and its oauth callback reach the container
- fcbf230 feat(devsbd): check whether exec'd processes land in the container's cgroup and warn on run, start and inspect when they don't, so a docker-in-docker dockerd that rootless runc before 1.4.1 left outside it fails with a reason instead of a bare cgroup.procs error
- 60cb250 fix(services): recreate a new service network whose subnet covers a host route, gateway or nameserver, and let gc remove unused networks on docker, so rootless docker can no longer hand out the lan's range and cut every container off from the host's dns
- fe83df6 feat(tui): switch an instance's profile from the dashboard with P or :profile, carrying each sandbox's allowed profiles on its row so the picker and the drift flag read one resolve
- b66d3e7 feat(profile): switch a running instance's profile with devsandbox profile or instances.setProfile, checked against its sandbox's allowed set, so moving an instance between work and personal needs no rebuild and stays the user's call
- 58ed3ac feat(open): open a url with the browser this host's profiles.toml maps the instance's profile to, so work sandboxes can open in a work browser and personal ones elsewhere; commands only ever come from the opening host's own file
- 33efedc feat(profiles): show an instance's profile in ps, inspect, the snapshots and the dashboard, and flag one its sandbox no longer allows, so a config change that drops a profile is visible instead of silently moving the instance
- 7896c4a feat(run): put every new instance in one of its sandbox's profiles (--profile, else the last one chosen, else the first), and dispatcher children in their parent's or nowhere, so the profile is always the user's choice and never the container's
- 819915f feat(config): declare profiles and which ones a sandbox's instances may be in, so instances can later be placed in one (work, personal) that picks their browser and, later, their credentials; membership is host routing, so it stays out of the config hash
- a89ba7b feat(devsbd): answer as xdg-open and the debian browser alternatives and point BROWSER at it, so programs in a sandbox that open a url hand it to the host instead of failing for want of a desktop; an image's own /usr/local/bin/xdg-open is left alone
- 3db5833 feat(open): take a container's open record in the bridge's sink and open http(s) urls with the host's opener, so a url a sandbox asks for can land on the desktop instead of the inbox; ttl, scheme and rate limit guard it, and the display comes from the user manager since a serve install'd unit starts before the session imports it
- 0a36137 docs(plans): freeze the inbox and order open routing, then an orchestrator interface, helper-rpc runs and the inbox's removal before fleet step 13, since step 13 as written would federate the inbox an external orchestrator replaces; split open routing step 1 into 1a-1c
- fb6e3fe test(devsbd): widen the stalled-stream keepalive test's timeout to 1 s over a 3 s watch, since 300 ms failed on a loaded ci runner while still catching pings blocked for good
- 7c8c780 ci(windows): build the windows binary on every push, since its cfg(unix) gates are otherwise first compiled by a release tag

</details>

## 0.9.0

One user model on every runtime: inside a sandbox you are a user with your host uid/gid, so workspace files come out owned by you on rootful docker, rootless docker, rootless podman and VM-backed runtimes alike. Browsers keep their own sandbox wherever it can work, and tools are told when it can't. Interactive `exec` sessions survive a dropped connection: `--attach` gets the program back, and a machine's terminal reconnects by itself. Machines become one fleet: members with their own keys and trust, a hub, routing through other members, `run --place` to send a sandbox where there's room and `devsandbox fetch` to bring the work back. **Fleet is experimental in 0.9.0:** its commands, config, files and the protocol between machines may change between releases with no migration, so don't use it for anything you can't redo. Its entries are grouped under *Experimental: fleet* below.

**Behaviour change: sandboxes run as the host user by default (`identity = "host"`).** The config's `remoteUser` (else `containerUser`, else the image's `USER`) is adopted with your host uid/gid, keeping its name, home and shell. A config that assumes root in the container (mounts or paths under `/root`, a root `remoteUser`/`containerUser`) can break under it, so `run`, `start` and `rebuild` now offer to update it first (the dashboard asks too), and `identity = "image"` keeps the old behaviour. Existing instances keep the user they were created with until rebuilt (`devsandbox rebuild --force <name>`).

```toml
[sandbox.legacy]
identity = "image"   # users as written, no remapping
```

**Machines added with 0.8.0 must be added again** with `machine add`: their old links are refused (see *Experimental: fleet*).

### Added

- **Sandboxes run as the host user, planned per runtime mode.** `run` probes the runtime's user-namespace mode (rootful, rootless docker, rootless podman, VM-backed) once per runtime context, picks how to create and exec the container so the adopted account ends up with your ids, and prints the plan in one line (`identity: rootful: exec as vscode, remapped to 1000:1000`) plus any warning. On rootless docker, where root is the host user, execs run as root with `HOME` set to the account's home. With no account to adopt, the sandbox runs as root with a warning recommending the `common-utils` feature. A docker socket mount gets the right group, and SELinux-enforcing hosts get their binds relabelled. `--reprobe` on `run` and `rebuild` probes the mode again.

```bash
devsandbox run web --reprobe
```

- **`identity` config field.** `identity = "host"` (default) or `"image"` (users taken literally, as before). When it's unset, `updateRemoteUserUID = false` means `"image"`, so devcontainer configs that opt out of uid remapping keep doing so.

- **Updating configs that mount into `/root`.** Before `run`, `start` and `rebuild`, on a terminal, devsandbox lists the config entries that break under host identity and asks `[u]pdate / [c]ontinue as is (don't ask again) / [s]kip this time`. Update rewrites the config file in place, comments and layout kept: `/root` becomes `${containerEnv:HOME}`, a root user is removed (or kept with `identity = "image"`), and it names the instances that now need a rebuild. A YAML config gets the edits to make by hand. Off a terminal, under `run --json` and from autostart, `run` prints one warning line instead. The dashboard flags these sandboxes in its header (`N sandboxes use /root (U to update)`) and Detail panel, and offers the same update when it opens, on `U`, and before `run`, `start` and `rebuild`. Machines' configs are checked on the machine. API: `config.findings`, `config.migrate`, `config.ack` (`docs/reference/api.md`, *Config*).

- **`${containerEnv:NAME}`.** Resolves at create, once the image is built, from the sandbox's `containerEnv`, else the image's `ENV`, else for `HOME` the home of the account the container runs as. It works in `mounts`, `shell-rc`, feature mounts, `containerEnv` and `remoteEnv`, so a mount can land in the user's home whoever that is, and `PATH = "${containerEnv:PATH}:/opt/bin"` extends the image's `PATH`.

```toml
mounts = ["source=${sharedVolumes}/gh,target=${containerEnv:HOME}/.config/gh,type=bind"]
```

- **Browsers keep their sandbox.** Docker sandboxes are created with devsandbox's seccomp profile: docker's default plus user namespaces for unprivileged processes, which Chromium's and Electron's own sandbox needs (podman already allows it). That opens kernel surface docker's default closes; `userns = false` keeps docker's default profile. Where execs run as root (rootless docker, root images), `chrome`, `chromium` and `google-chrome` go through a wrapper that starts the real browser at a non-root uid; `DEVSANDBOX_CHROME` (and `CHROME_PATH`, `CHROME_BIN`, `PUPPETEER_EXECUTABLE_PATH`) point at it, so a Playwright script passes `executablePath: process.env.DEVSANDBOX_CHROME` and `chromiumSandbox: true`. Root plans also silence pip's and bundler's root warnings.

```toml
[sandbox.web]
userns = false
```

- **Tools are told whether a browser sandbox works.** Each new container checks whether a browser sandbox can start there, and `run` says so (`browser sandbox: on`, or `off (<why>); sandbox-off knobs set`). Where it works, every exec gets `DEVSANDBOX_BROWSER_SANDBOX=1`; where it doesn't, the tools' sandbox-off knobs (`PUPPETEER_DANGEROUS_NO_SANDBOX`, `ELECTRON_DISABLE_SANDBOX`, `QTWEBENGINE_DISABLE_SANDBOX`, `PLAYWRIGHT_MCP_SANDBOX=false`, `CHROMIUM_FLAGS=--no-sandbox`). Keys you set in `containerEnv` or `remoteEnv` win. `inspect` prints the verdict; instances created before this say `not recorded` until rebuilt.

- **Resumable `exec` sessions.** On an instance with the helper, a tty `exec` runs in a session that outlives the client: if the terminal or connection goes, the program keeps running, and `exec --attach` gets back to it (the one detached session, a pick list when there are several, or `--attach=<id>`). `--sessions` lists them, `--session <id>` runs in a named one, attaching if it's live. Dashboard terminals run in sessions too, so a shell closed with the dashboard can be reattached from the CLI; the Detail panel shows `sessions: N (M detached)` and the row a `▣N` badge. Ended sessions are cleaned up after a few minutes; detached ones stay until removed.

```bash
devsandbox exec web --sessions
devsandbox exec web --attach
devsandbox exec web --attach=1790000000-a1b2
```

- **Machine terminals reconnect.** A tty `exec` on a machine's instance, and a dashboard terminal tab on one, reattach to their session when the connection drops (`connection lost, reconnecting… (Ctrl-C to stop)`, backing off up to 10 s), instead of ending the program's terminal. To keep the connection's own failure apart, a program there that exits 255 reports 254.

- **`exec --service <name>`** opens a terminal in a service container the instance uses (its command, else a login shell).

### Fixed

- **Feature mounts under `${sharedVolumes}` work on a first run.** A feature's bind mount whose source is under `${sharedVolumes}` is now created when missing, like a config mount, instead of skipped with a warning. Other missing feature sources are still skipped.
- **`caches` work for a non-root user.** Cache mounts now go to `/var/cache/devsandbox/<name>` instead of `/root/…`, which a non-root `remoteUser` couldn't reach. The tools find them through their env vars as before.
- **Same-named sandboxes in two config roots no longer clobber each other's images, nor does sandbox `foo-feat` clobber sandbox `foo`'s features image.** Built images are tagged per config root, one prefix per kind (`devsandbox-img-<root>-<sandbox>`, `devsandbox-feat-<root>-<sandbox>`, `devsandbox-img-svc-<root>-<service>`), so the first `run` or `rebuild` after upgrading builds them again; images under the old tags are left for `docker image prune`.
- **`${localEnv:NAME:default}` uses its default.** An unset `NAME` now expands to `default` (everything after the `:`) instead of empty; a set one, even to empty, to its value. `${containerEnv:NAME:default}` works the same.
- **Running devsandbox as root on rootful docker or podman works.** Instead of failing to remap the adopted account to uid 0, execs run as root with `HOME` set to the account's home, as on rootless docker.
- **The dashboard's build log follows a running build**, refreshing within about 100 ms instead of only on snapshots.
- **Dashboard prefills no longer fail as ambiguous.** `r`'s prefill and tab completion, and `p`'s port prefills, write a local name a machine also has as `@/<name>`, so the line submits.
- **Machines' rows stay current.** A late update from a machine could bring back a root that was dropped, or overwrite a newer snapshot with older rows.
- **A signal no longer fails a command talking to the host daemon.** An interrupted read of the daemon's reply is retried instead of failing the command.

### Experimental: fleet

Everything in this group may change between releases (commands, `member.toml`, the fleet's files next to `state.toml`, the protocol between machines) with no migration. Don't use it for anything you can't redo.

- **One link per pair of machines, under the machine's trust.** Everything done on a machine (CLI commands, verbs, terminals, port forwards, the ssh agent) rides one held link instead of an ssh connection per use; ssh carries only that link and `machine add`'s probe. Links from before this release are refused until both ends have keys and a signed member list, so add 0.8.0 machines again. What a link reaches is the machine's own `machine trust` (`worker` by default): a machine you drive freely needs `machine trust full` there.

- **Machines form one fleet around a hub.** `machine add` joins fleets: the machine joins this host's fleet, this host joins the machine's, or (neither in one) the two start one with this host as hub, `--hub` making the target the hub instead; two different fleets are refused. A laptop joins an always-on server's fleet with `machine add <server>` and dials it, so the server never needs ssh into the laptop. A machine with no config roots (or none picked) can be added and runs only other members' configs. Every member sees the whole fleet. `machine rm <name>` takes a member out (`machine rm <this host>` leaves); forgetting only the link is `machine unlink <name>`. `machine hub <m>` moves the hub role with no link changing; members that were offline follow when they reconnect, and a hub that's down can be replaced unless it's the machine that created the fleet.

```bash
devsandbox machine add me@my-server --hub
devsandbox machine hub my-server
```

- **Member keys and a signed member list.** Every machine has its own key (`machine key` prints its fingerprint, `machine key rotate` replaces it without leaving). Only the machine that created the fleet signs who belongs, and every member checks the list; every link checks both ends' keys against it, so no machine can pass itself off as another member or as the hub. `machine add` shows the other machine's fingerprint to confirm (`--yes` skips it off a terminal). `machine rm`, `machine key rotate`, `machine hub` and adds typed on another member go to the creating machine, which shows a desktop notification: `machine pending` lists them, `machine approve <id>` and `machine deny <id>` decide. A machine added by another member shows as `introduced by …` in `machine ls` and can't add others until approved.

```bash
devsandbox machine key
devsandbox machine add me@my-server   # my-server's key fingerprint is SHA256:…
devsandbox machine pending
```

- **Each machine decides what others reach on it: `machine trust` and `machine roots`.** `worker` (the default) admits only this host's own config roots (those with instances, plus the ones `machine roots add` picks) and the code placed on it, and holds placed configs to a worker policy: binds only under the placed code, no extra capabilities or devices, no `initializeCommand`, and host networking, the runtime socket, `${localEnv:…}`, public ports and the like only where `[allow]` in `member.toml` permits. `full` gives other machines what a local client has. When a machine on the hub's side has an ssh link into this one (a shell that could change its trust), `machine trust` warns and `machine ls` and the Machines tab mark it `exposed via <machine>`. On every machine and under any trust, `run`, `rebuild` and services refuse a bind mount, build context or build secret that would expose the machine's key (`$HOME`, the data dir, `/`, …), naming the path.

```bash
devsandbox machine trust full
devsandbox machine roots add ~/sandboxes
```

- **Routing through the fleet.** Members share a signed graph of their links, so a machine with no link to this host is `routed via <machine>` in `machine ls`, and commands, verbs, terminals, port forwards and `run --place` reach it through the members in between, trying the next path when one is down. Routed streams are encrypted end to end and prove which member they came from, so a machine in the middle can't read, alter, replay or speak for them, and the far end applies its own trust to the real origin. The ssh agent is a per-machine grant (`machine set <m> --agent on`) that reaches the granted machine over any path; a machine in the middle's own grant never carries over.

- **Placed runs: `run --place`.** A typed `run` always runs on the machine whose config it names. `run --place` (also `:run … --place` in the dashboard) asks the hub where the new instance goes: the hub or the machine with the most headroom against its soft caps (`[caps]` in `member.toml`; `over cap: …` warns, never refuses), and says where (`placed on <machine> (…)`). Placed elsewhere, the config root and the folder's branch move there first, straight from your checkout with no remote needed: unpushed commits, a local-only branch and the uncommitted work of the branch you have checked out (untracked files included, ignored ones not) all go; a repeat placement sends only what that machine lacks, and the hub keeps a copy of each repo placed elsewhere. The instance is that machine's, `<machine>/<instance>`. A sandbox whose config ties it to this host (binds outside what moves, `${localEnv:…}`, shared volumes, the runtime socket, `caches`, `privileged`, `initializeCommand`, global services, build paths outside the root) runs here with a note naming why, as does one with `placement = "home"` or when the hub is unreachable.

```bash
devsandbox run web --place --branch fix-login   # placed on lap (mem 71% free, …)
```

```toml
[sandbox.web]
placement = "home"   # run --place never moves it
```

- **`devsandbox fetch`: placed work comes back.** `devsandbox fetch <machine>/<instance>`, on the host that placed it, brings the instance's branch and a snapshot of its working tree into the checkout it came from as hidden refs (`refs/devsandbox/<machine>/<instance>/heads/<branch>` and `…/wip`); your branches, index and working tree are never touched. `rm` of a placed instance fetches it back first and refuses if it can't (`rm --force` skips that); `done` fetches back too, warning if it can't.

```bash
devsandbox fetch lap/web-2
git log refs/devsandbox/lap/web-2/wip
```

- **Members follow the hub's build.** A member runs its hub's exact build, downgrades included, so a fleet never mixes protocols. A hub on a release has its members download that release from GitHub (linux x86_64/arm64, macOS arm64), installed only once its checksums verify against the signing key built into devsandbox (releases now ship `SHA256SUMS.sig`); the download is time-bounded, and a member stops retrying where no release exists for its platform. A hub on a dev build (from source, `cargo install` included) hands its binary to members on the same OS/arch that set `dev-builds = true` in `member.toml` (or whose trust is `full`).

### Internal

- **Gated tests run under rootless podman on CI**, alongside docker, so the rootless-podman identity mode is exercised.
- **Host-to-helper RPC channel.** The host calls the in-container helper over the bridge instead of a fresh runtime exec per request; the dispatcher's `wait` and `follow` are one held stream instead of an exec per poll.
- **Release builds are checked and signed.** CI refuses a release whose binaries don't report the tag's version, commit and platform, and signs `SHA256SUMS`.

<details><summary>Commits</summary>

- 85d19ce feat(release): sign the release checksums and have members verify them against an embedded key before installing, since a checksum from the same release would share the asset's trust root
- 2fc706e ci(release): fail a release build whose fleet-hello isn't the tag's version, commit, published and platform, since members download these binaries and a wrong stamp makes them loop or refuse the hub
- c87ff13 docs(fleet): tag the fleet api @experimental and mark placement in the config spec, so the generated node-api and config pages flag fleet like the hand-written ones
- 391eb22 fix(fleet): bound a release download overall and stop following a published hub where no release exists for this platform, so a member never hangs on a trickle or retries a doomed download at every link
- d82126a docs(site): badge fleet mentions on indexed pages as experimental, since 0.9.0 ships fleet before its design settles
- 9074557 fix(fleet): mark release builds published and check a downloaded release's whole build, not just its version, so released members follow their hub instead of looping on a moved tag
- 82639ea docs(site): draw the fleet architecture page's machines as a data-driven FleetDiagram, so the diagram stays in step with fleet-data.ts
- c24c2ea feat(site): say what devsandboxes is in the home title, add schema.org app data, a robots.txt pointing at the sitemap and noindex on /architecture, so search engines rank the docs for what people search and keep the contributor pages out
- 88476e4 docs(fleet): correct step 12's docs where a review found them claiming more than the code does (the fetch-back gate's guarantee, WIP reaching every placed run, the one ref left in a user's repo, a rename skipping fetch-back), so the docs say what is built
- 4e40da8 docs(fleet): close step 12 with its as-built note, status (steps 1-12 shipped, next 13, the transfer extras parked) and the changelog, so step 13 starts from code that moves and comes back
- fe9a6dc feat(fleet): rm and done of an instance this host placed fetch it back first (rm refused when that fails unless --force, done with a warning), so removing placed work never loses what was done there (fleet step 12f, decision 77)
- e1479af feat(fleet): devsandbox fetch pulls a placed instance's branch and a WIP snapshot back into the checkout it was placed from as hidden refs, recorded in placements.json and admitted on the worker only under the caller's fleet root, so work done elsewhere comes home without touching the user's branches (fleet step 12e, decision 76)
- 6ea2118 fix(fleet): recut a moved checkout no instance mounts and leave a mounted one's tree alone, since every new checkout is dirty from its WIP and a repeat placement's fast-forward either failed on it or moved code under a running instance (fleet decision 73 amended)
- 306f625 feat(fleet): a member placing on another machine also sends the same refs into its hub's cache, best effort with a note, so a repo's latest work outlives the laptop it came from (fleet step 12d, decision 75)
- 6db6684 feat(fleet): placement bundles each folder from its own checkout with a WIP snapshot and asks no origin, so repos without a remote, unpushed commits and uncommitted work can be placed (fleet step 12c, decisions 72, 73)
- 8d54cb2 feat(fleet): a worker keeps one repo cache per repo and sender and cuts checkouts from it, and code.haves tells the sender what it has, so a repeat placement sends only the delta and never the same root twice (fleet step 12b)
- 0122d17 feat(fleet): repo identity by root commits, WIP snapshots through a temp index, delta bundles over haves and every host git bounded with its process group, so transfer v1 builds on plumbing that never touches the user's index or hangs (fleet step 12a, decisions 71, 73)
- cbe1a80 docs(fleet): break step 12 into seven sub-steps and record decisions 71-77 (identity by root commits, sends from the source checkout with no origin, WIP only into a fresh checkout, the hub mirror best effort, fetch-back pulled into hidden refs), and say step 13 is the one waiting on helper-rpc's runs, so transfer v1 starts from a settled design
- f72872f docs(open): plan routing container url opens to the user's desktop, with per-instance profiles
- 619bab2 docs(fleet): say a dead hub can be replaced only while the authority is up, since a fleet made without --hub has them on one machine and the step 11 docs promised more
- 45cb4e7 docs(fleet): close step 11 with its as-built note, status (the swap moves the role only, a link can drop twice after it) and the changelog, so step 12 starts from the hub role as it moves
- b97a0be test(fleet): a member down during a hub move follows at its next proof, hub-only calls follow the log's hub and an old hub stops saving remotes, so every role reader is shown to follow a live move (fleet step 11b)
- 5b8a979 feat(machine): machine hub <m> moves the hub role by a hub entry signed on the authority or proposed and approved there, each host following only once the change has left it, so the role can move off a laptop or a dead hub without cutting the links that carry it (fleet decisions 68, 69)
- b8aaed8 docs(fleet): break step 11 into three sub-steps and record decisions 68-70 (a hub entry signed only by the authority, followed once the change has left the host, the role moving without the view's reach), so the swap lands on a settled design
- 73fa298 test(machines): hold the machine's daemon in the api tests' pair and shut both down over held connections, since with nothing holding it the machine idled out before finish
- f976d60 fix(machines): store a pushed root's rows only while remotes lists the root, and send a roots change after the sync, so a late push can't revive a dropped root nor an early one be lost
- efc868b test(fleet): wait for the no-log refusal as unreachable with its error, like the clash test, not just not connected
- 92e436a fix(fleet): retry interrupted reads in the route refusal, link.attach and notify replies, since a timed socket read fails with eintr even under sa_restart
- db5d07d fix(serve): retry an interrupted read of the hello reply, since a timed socket read fails with eintr even under sa_restart
- f753d24 test(fleet): inject m's report over b's link and wait for box's report, since k's flood skips the peer a change came from
- b75d33e fix(machines): send a roots-only entry change to the running link instead of restarting it, so a new inbound machine's link doesn't drop just after connecting
- 9dd4828 fix(serve): add a watched root's local params and its watch under one lock, and publish machines one at a time, so a watch's snapshot isn't pruned or overwritten with older remotes
- ecccddc test(fleet): ignore the forged proof's write, since the answerer may refuse an oversized one and hang up before the body
- 27ccfd3 test(devsbd): wait for the hang-up after a peer's drop, since a concurrent fork keeps the socket open until its exec
- d1c7575 test(fleet): wait_box returns the row its condition matched, since a re-read can see a link retry that cleared the error
- b3a0ef3 docs(fleet): state what a transport owes a link, since links add no encryption of their own
- 03e3baf docs(fleet): close step 10c with its as-built note, status (routed streams encrypted, agent grants over any path, grant-as-exposure parked) and the changelog, so step 11 starts from sessions as built
- 4e08ea4 feat(fleet): an agent reaches a member it granted over any path, routed or a link the member dialed, through an agent-route socket probed only while the granter's report lists it, so agent consent is per member and never comes from a relay (fleet decisions 58, 66)
- e0b890c feat(fleet): agent access is a per-member grant in member.toml, by key and following rotations, set by machines.set on any machine and published in the member's link report, so routed and direct agent streams can follow one consent rule (fleet decisions 65-67)
- 24f68fb feat(fleet): routed streams are end-to-end sessions between their two daemons (ephemeral keys signed in the opening, sealed records), so a relay carries ciphertext it can't read, alter, replay or reflect; adr 0046
- a87642d feat(fleet): session layer for routed streams (ephemeral x25519, per-direction hkdf keys, chacha20poly1305 records with an authenticated end), so 10c can make a relay carry ciphertext only; plan decisions 61-67 and the 10c sub-steps
- 413d61d chore: update changelog
- f10b5c9 docs(fleet): close step 10b with ADR 0045 (a routed stream proves its origin per stream), 0043 accepted and 0041 removed, the routing docs as one account, its limitations and an as-built note, so 10c starts from routing as it is
- b4fdffc feat(machine): machine trust worker warns, and machine ls and the Machines tab show, when a machine the hub's side controls dials this one over ssh, worked out from the link graph, so a worker setting that a shell can rewrite isn't mistaken for protection
- 08ac478 feat(fleet): proposals, removals, forgets and run --place reach their member over any path, and every member floods graph changes to its links, so the fleet works for members with no direct link to the authority, the hub or the worker (lifts decision 49's direct-link limit)
- de6c450 feat(machine): a member reached only through others is a routed machine, listed as such and taking quick calls, verbs, terminals and forwards over its route, so machines seen through the hub are no longer view-only (fleet decision 60; the agent stays direct until 10c)
- 5b7ea54 feat(fleet): a route-<member>.sock for every member with no link up here, opening each stream over the graph's paths in order and failing over to the next, and terminals, forwards and code moves fall back to it, so a member is reached through the fleet when no direct link is up
- abfe3a2 feat(fleet): both ends of a link relay a routed stream to a next hop that's up and, as its destination, serve the inner channel under this host's trust for the proven origin, so a member is reachable through others whatever the relays' own trust
- d22fa6f feat(fleet): a routed stream's opening on a ROUTE channel, its header checked at every hop and its origin and destination proving their keys to each other over fresh nonces, so no relay can speak for the origin, replay it or pose as the destination
- 156214d feat(fleet): every member signs a report of its links on change and sends it to the hub, which pushes the graph to its members, and any member hands its copy to a neighbor on link-up, so each member holds the fleet's link graph to route over
- 56bbf09 feat(fleet): a link graph of members' own signed link reports, taken only by the reporter's key in the log and newer than the last, with paths ordered direct, fewest hops, through always-on members, longest up, so routing (10b) has a graph no carrier can forge
- 840787f docs(fleet): break step 10b into nine sub-steps and record decisions 53-60 (a ROUTE channel, per-stream origin challenge, source routing, relaying isn't access, routed origins as direct peers, AGENT direct-only until a per-member grant in 10c, signed link reports, routed machines as rows), so routing lands on a settled design
- d9e7ead feat(config): placement = "home" pins a sandbox to the host whose config names it, so run --place never moves it even where nothing inferred would keep it home (fleet decision 40)
- 17e88ea feat(fleet): run --place keeps a sandbox home when its config ties it there (binds outside what moves, ${localEnv:…}, shared volumes, sockets, host-only features, build paths), saying why before the hub is asked, so nothing moves to a worker only to be refused by its policy (fleet decision 40)
- 2c28f0f feat(run): a typed run stays on the member whose config it names and only run --place asks the hub, so the user's own sandboxes never wait on or move through the fleet (fleet decision 38; --here goes, nothing is placed by default)
- e0bb55d chore(deps): bump sha2 to 0.11 so it shares one version with ed25519-dalek
- bf5cd91 docs(fleet): close step 10a with ADR 0044 (one authority signs membership), an as-built note, status, changelog and module map, so routing (10b) starts from member identity as it is
- 6d3421f feat(run): refuse any container bind or build path that reaches the member key, on every host and under any trust, so a sandbox can never read the key that proves this machine to the fleet
- cc080f1 feat(fleet): machine key rotate replaces a member's key through a rotate entry countersigned by the old key, signed on the authority or proposed to it, the new key taking over and every link redialing once the log lists it, so a key can be retired without leaving the fleet
- 3c45e63 feat(fleet): machine rm revokes the member's key in the membership log, signed on the authority or proposed to it and approved there with machine pending|approve|deny, and a signed change floods to the members over fleet.sync before the step-9 removal follows it, so only the authority's key ends a membership
- ca3943b feat(fleet): a link peer carries the key it proved and its introducer, the hub-only fleet calls are admitted by the hub's key in the membership log rather than the name the link announced, and machine ls marks introduced members, so a relay or a stranger with the right name gets nothing
- 876a3cc feat(fleet): both ends of a link prove their member keys against the membership log after the hellos, the end behind taking the entries it lacks and a fork or another fleet refused, so no device acts as a member or the hub without that member's key
- 418a3ea feat(machine): machine add signs the joining machine into the fleet's membership log (genesis by the creator, adds by the authority, introductions by other members) after the user confirms its key's fingerprint, and every host takes its hub from the log it adopted, so membership is signed before links start checking it
- 7015c9a feat(fleet): a hash-chained membership log signed by the fleet's authority, with introductions held beside it and a membership.json store, so who belongs to a fleet is something every member can verify rather than take from the hub
- 9bb5ea5 docs(site): catch the bridge page up with the helper protocol as built: rpc as the one host-opened channel, port queries, the daemon's full caps, and the serve daemon as a takeover trigger once machines follow their hub's version; fleet-only channels pointed to, not listed
- fbce32b feat(fleet): every member has an ed25519 key in a 0600 member.key, shown by member.get and machine key, with signed statements whose versions only go up, so the membership log and link proofs of step 10a have keys to sign with
- 2486e9b docs(fleet): break step 10a into eight sub-steps and record decisions 48-52 (the fleet's creator is its authority, forwarded changes approved there, a single-writer membership log with introductions beside it, the cap while trust is per host, a file key store for now), so each piece of identity lands on a settled design
- d4455ec feat(machine): machine add --hub makes the target the hub of a new fleet, so a laptop holding the configs can make an always-on server the hub without the server sshing into it (fleet decision 36)
- 4af90c0 feat(machine): machine add takes no config roots when the machine has none or none are picked, so a hub or worker that only runs other members' configs can join (fleet decision 37)
- c0b31aa docs(fleet): make H the only authority, cap introduced members by their introducer and add end-to-end sessions as step 10c, so a less trusted always-on hub or relay can't mint members, swap keys or read routed streams
- fe72296 docs(fleet): record decisions 36-44 (machine add --hub, rootless members, typed runs stay home, mesh-held dispatcher config and state, inferred and pinned placement constraints, named host resources as the target, identity before routing as step 10a), so the hub-on-a-server setup and what binds a sandbox to a host are settled before step 10 starts
- d486014 docs(fleet): mark step 9 shipped with an as-built note, so step 10 starts from members, the join rule and hub-placed runs as they are
- e832892 feat(fleet): a member's run asks the hub's fleet.place where to go and moves its code there over its own links, running here with a note when the hub can't answer, so placement has one decider for the whole fleet
- 001ccfa feat(machine): machine rm takes a member out of the fleet through the hub's fleet.leave/forget, machine rm of this host leaves, and machine unlink keeps the old link-only removal, so membership can shrink as well as grow
- 582b629 feat(fleet): a member watches its hub's federated view and shows the hub's other machines as view-only via rows, the asking member's own rows never sent back, so every member sees the whole fleet before routing can reach it
- 9121363 test(machine): the fake peer tolerates a handshake that closed before its reply, so the sentinel-in-a-link-stream case stops failing on EPIPE under load
- 581389b feat(machine): machine add joins the target to this host's fleet, this host to the target's, or starts a fleet of two, refusing two hubs and a name the fleet has, so every link is made inside one fleet whose members go by pinned names
- 98d5c06 feat(fleet): the hub is member.toml's hub, named in every link's hello and followed at runtime, so membership has one home the join rule can write and two fleets never share a link
- 3e5bb50 docs(site): rename host-and-helper to host and containers and catch its diagram up with the helper as built: the bridge carries the host's RPC calls (sessions, tracked runs), tty execs run in helper sessions, agents relayed by other machines come before the daemon's own; fleet is pointed to, not drawn
- a1bb25d docs(fleet): break step 9 into 9a-9f and record decisions 31-35 (hub-decided placement, hub-only leave/forget, view-only indirect members, the hub named in the hello, member names as registry names), plus key-pair identity as an open question, so each piece of membership lands on a settled design
- 3fa327c docs(fleet): finish the one-socket-per-link wording, hub rows persist
- fda8634 refactor(fleet): one link socket per machine, channel named by first byte
- 95a0839 docs(site): an interactive machines-to-fleet page from identity landing to step 8, so readers see why machines became one fleet before drilling into how
- 941b105 fix(tui): re-read a followed build log 100 ms after each answer and wake the event loop every 30 ms meanwhile, so the 250 ms idle wake no longer stretches each refresh past half a second
- 9ddf242 fix(tui): re-read an in-flight build log every 500 ms instead of only on snapshots, so the modal follows a build as it writes
- 2d20b5a fix(tui): p's port prefills write a local instance or service a machine also has as @/<name>, so the forward submits instead of failing as ambiguous
- e97ec11 fix(tui): r's prefill and tab completion write a local name a machine also has as @/<name>, so the line submits instead of failing as ambiguous
- 08e8279 docs(fleet): mark step 8 shipped with one kind of machine on one link per pair, so step 9 starts from what's true
- b9cab24 feat(fleet): drop lending, offered machines and drain, and count each dialed link as a holder, so a laptop joins with machine add <hub> and stays up as one kind of machine
- dd4d2ed feat(machine): a dialed host holds a link to each inbound neighbor and a hub places on every connected machine, so a laptop that runs machine add <hub> is a machine there like any other
- a83207c refactor(machine): delete the per-use ssh argvs, the agent relay, devsandbox tunnel's ssh half and the relay's session env, and drop the sentinel inside link streams, so the only ssh to a machine is its link and machine add's probe
- bfc7846 feat(machine): dashboard terminals, forwards and port reach every machine over its link's PTY and TUNNEL channels, so nothing per-use dials an ssh machine around its trust
- 90c7ee3 feat(machine): CLI re-runs on every machine are API calls and PTY dials over its link, so an ssh machine's commands go through its trust like an offered worker's
- 2e1bd6d docs(fleet): break step 8 into 8a-8f and record decisions 27-30 (no sentinel in link streams, inbound neighbors as machines, the row kind, the agent's direction), so each removal lands after its replacement
- 23ecf62 docs(fleet): mark step 7 shipped with ssh machines on one peer link per pair, so step 8 starts from what's true
- e5b8f78 feat(machine): every ssh machine is held as a fleet-link --peer link whose sockets every client dials, its agent over AGENT and a hub's version followed, so an ssh machine reaches and is reached under trust over one link per pair
- 6af5483 feat(fleet): fleet-link --peer binds the dialer's sockets, hands its streams to the daemon with link.attach and announces it as an inbound neighbor, following a hub dialer's build, so a dialed machine serves its link under its own trust
- 4286ca8 feat(fleet): link.attach takes a channel and hands the connection to that channel's server under the peer's trust with its own fleet root, so a link's far end can pass every stream to its daemon over the socket
- b1cd7d3 refactor(fleet): links dial through one transport seam and both link roles share one body that can bind sockets and answer opens, so ssh is swapped in one module and either end of a link can serve local clients
- 8660be9 docs(fleet): split one link per machine pair from one kind of machine and renumber the rest, recording decisions 23-26 (both ends bind and answer, per-peer fleet root, versions on the hub flag, lend.toml with lending), so step 7 ships in small commits without regressions
- 3ce588f docs(fleet): mark step 6 shipped with member.toml and the trust table on both kinds' connections, so step 7 starts from what's true
- 1d956a0 feat(machine): gc on an offered worker is a daemon verb its member's full trust admits and worker trust refuses, so host maintenance over the link follows the member's setting
- aa25738 feat(machine): an ssh machine's api relay attaches its connection as the linking host's with link.attach, so the machine's trust table applies to it as to a lending link
- 2281189 feat(machine): machine add records the picked roots on the machine with machine roots add there, so its worker trust keeps admitting them once no instance holds them
- 952c42e feat(fleet): a lending link's table admits the member's own roots beside its fleet root under worker trust and the whole API but member.* under full, so trust, not lending, decides what a remote caller reaches
- 9f29d4d feat(fleet): member.toml holds a member's name, trust, roots, allowances, caps and dev-builds behind member.get/set and machine trust, so trust has a home before the trust table reads it
- b28e1d8 docs(fleet): mark step 5 shipped on offered workers' links, so step 6 starts from what's true
- 8b3e040 feat(exec): service terminals and terminals into helper-less or non-root-helper instances on an offered worker run as a runtime exec under a host pty there, and exec --service opens a service's shell, so no terminal is refused over the fleet link
- 9abbf50 feat(exec): a non-tty exec on an offered worker runs as a piped PTY stream into a runtime exec there, so scripts and pipes work without ssh to the worker
- f0308d9 feat(machine): service ls and a followed build log on an offered worker go over the API, and its snapshots no longer show other roots' isolated service containers, so the hub sees only what's lent
- 8e5707c feat(machine): ps and stats on an offered worker are quick calls cut to what it lends, so they work without re-running devsandbox there
- 709466f docs(fleet): split one kind of machine into steps 5-9 behind a transport seam and renumber the rest, recording the answered open questions as decisions 17-22, so each step is one reviewable change
- ed7a621 docs(fleet): mark step 4 shipped on offered workers' links and settle the daemon-side attach question, so step 4b starts from what's true
- 67a9dd5 feat(machine): logs, inspect, done, rename, ls and status on an offered worker run as API calls within its trust, and the rest say why they're refused, so the CLI never re-runs devsandbox on a worker
- c39a57c test(fleet): the agent gate test tolerates a refusal closing before its write, so it stops failing under load
- f0320ad feat(fleet): the hub's ssh agent reaches an offered worker's instances over the fleet link's AGENT channel while its entry has agent on, so agent forwarding needs no ssh relay to the worker
- 1a2aaf4 feat(fleet): port forwards to an offered worker ride the fleet link's TUNNEL channel into a bridge there, so forwards need no ssh to the worker
- 5435dca feat(fleet): exec and dashboard terminals on an offered worker attach over the fleet link's PTY channel, reconnecting as over ssh, so workers need no inbound ssh for terminals
- de317bc feat(fleet): a worker serves PTY streams as helper session attaches and lists its instances' sessions, so the hub can open terminals without ssh to the worker
- f87d0f2 refactor(fleet): a link serves a table of channels and either end opens any the peer serves, so PTY, TUNNEL and AGENT can ride the fleet link
- b20420f chore(skills): orchestrator breaks down an existing plan's rollout step instead of writing a new plan, so design plans can be executed step by step
- 5d9cecb docs(fleet): links are the ssh pairs machine add makes, routed over a graph, with trust applying to every caller, so the hub is only a role
- fb0178d docs(exec): mark resumable exec step 4a-4d shipped, leaving only the items after fleet step 1
- 8f0ee37 docs(fleet): one kind of machine, every machine a fleet member with its own trust setting, so configs live anywhere and machines are added one way
- 4b7c4ae chore(toolchain): list the helper's musl targets in rust-toolchain.toml, so a fresh checkout or rebuilt sandbox can build devsbd without a manual rustup step
- 760a41b fix(identity): plan a root host user on a rootful runtime like rootless docker, so running devsandbox as root stops failing on a remap to uid 0
- 72b96cb fix(images): tag features images devsandbox-feat-…, so a sandbox named foo-feat can't overwrite sandbox foo's features image
- e0dc02d fix(config): ${localEnv:NAME:default} and ${containerEnv:NAME:default} use their default, as devcontainers do, instead of looking up a variable named NAME:default
- 5a03e86 feat(devsbd): session attach, ls and rm over RPC, so the daemon can attach to a session without an exec, as fleet's PTY channel will
- 230d22a feat(fleet): run places a sandbox on the roomiest lending worker, moving its code first, so a hub spreads work without anyone picking machines
- 3c8b19e feat(fleet): move a sandbox's config root as a tar and its repos as hub-cloned bundles onto a worker, so a worker can run hub configs without credentials
- 8d54318 feat(fleet): a pure place over soft caps, locality and reachability, so the placed run has one tested rule for where work goes
- 2c10a2d fix(images): key image tags and feature build dirs by config root, so two roots with a same-named sandbox stop overwriting each other's images
- b214318 feat(fleet): a hub on a dev build pushes its own binary to workers that accept dev builds on its platform, so a dev fleet stays on one build
- 2b2bb3c feat(fleet): a worker follows its hub's exact published build, downgrades included, so a fleet never runs mixed protocols
- b7fd80b feat(fleet): a TRANSFER channel on the fleet link, size- and hash-checked, so binaries, config roots and bundles can move between hub and worker
- f59a05d feat(fleet): each daemon reports capacity and a worker its fleet root, so the hub sees placed instances and where there's room
- c5189f1 feat(fleet): hub mode keeps the daemon and every worker link up and saves remote rows, so a restarted hub shows its fleet before workers reconnect
- 3a65d5b feat(fleet): check every container a fleet-root config creates against the worker's lending policy, so a hub can't reach the laptop's host through a config
- e19a8f5 feat(lend): lend and fleet join|leave set lending through the daemon, applied live, so joining a hub needs no hand-edited file or restart
- 782b07d feat(fleet): a lending worker dials its hub and serves it a confined Worker table, so the hub reaches only what the laptop lends
- ca191f5 feat(fleet): a hub accepts worker offers as offered machines reached over the worker's own link, so a laptop can lend without the hub ever ssh-ing in
- e8f1123 feat(fleet): one link primitive for host-to-host muxes, shared with the agent relay, so a worker can carry the API to its hub
- a96b371 test(devsbd): send only the hello in the wire-mismatch check, so the supervisor's close can't reset the test's read
- fabb742 feat(dispatch): run ops call the child's helper over RPC when it offers them, so wait and follow are one held stream instead of an exec per poll
- bed361d feat(serve): a HelperClient over each bridge's RPC channel, so host code can call the in-container daemon with a queue, a log and cancel
- 65f14ff feat(devsbd): an RPC channel the host opens on the bridge, flow-controlled like Connect, so host requests stop needing a fresh runtime exec
- a409203 feat(tui): count an instance's exec sessions in instances.procs, so a detached session left behind is visible without --sessions
- 5c03315 feat(devsbd): version the session wire and check it before any takeover, so a client never displaces or garbles a session of another helper build
- 31f95b6 fix(devsbd): keep reading a session socket while the terminal stalls, so a displaced client still gets detached and exits
- a446f52 feat(devsbd): prune settled session dirs on session new and add session prune, so ended sessions stop hiding live ones from ls
- 30c14bb docs(plans): step-level landmarks and the user's fleet decisions, so implementers don't re-derive them from the code
- b2547f1 docs(plans): order resumable-exec, helper-rpc and fleet so fleet's PTY rides a daemon-side session attach instead of ssh exit codes
- 7716cb8 docs(test): say gated tests follow DEVSANDBOX_RUNTIME and rootless podman is now exercised on CI
- b939766 ci(podman): opt into the service-manager e2e, which fails rather than skips on CI
- 8869ad2 ci(podman): give the podman job a user session and isolated children its bus, so rootless builds get systemd cgroups like on a desktop
- f8e852c test: share rootless podman's store with isolated children and drop the last docker-only assumptions, so the podman job tests the code, not the harness
- 43041f1 ci: run the gated tests under rootless podman, the identity mode nothing exercised
- f971a2c test: drive gated tests through the selected runtime, scoping the seccomp ones to docker, so podman runs the same suite
- d1fe235 test(support): gate runtime tests on the selected runtime, with a docker_only scope, so the same tests can run under podman
- 6d6aaec docs(site): cover host identity, the /root prompt, browsers and resumable exec, so the site matches what ships next
- d0aed1d docs(changelog): notes for host identity, the browser sandbox, the /root migration and resumable exec
- b2c4d7c docs(identity): close the identity plan, with ADRs for the user model, the browser sandbox and the /root migration, and the living docs checked against the code
- d37a8f3 feat(tui): offer the /root migration when the dashboard opens and before run, start and rebuild, so dashboard users get the same choice as the cli
- 6ce79cc feat(run): ask before run, start and rebuild whether to update a config that mounts into /root, so the switch to host identity doesn't break sandboxes silently
- 7d6cee8 feat(tui): flag sandboxes that use /root in the header and Detail, so a config the identity change broke is visible before anything fails
- f6749d4 feat(serve): serve /root findings, their migration and acks over the API, so the CLI, the dashboard and machines check and fix a config the same way
- 384d751 feat(config): rewrite /root findings in place with toml_edit, keeping comments and layout, guarded by a file hash and a transient backup
- cca9216 feat(config): find the config entries that point into /root, each tied to the table that defines it, so a migration can rewrite them at their origin
- 0374df0 feat(config): resolve ${containerEnv:NAME} from the image at create, so configs can name the adopted home instead of /root
- f971a8c feat(devsbd): start browsers through a wrapper at a non-root uid on root plans, so Chromium keeps its sandbox where execs run as root
- 4f84442 feat(run): check the browser sandbox in each new container and give execs the env that matches, so tools turn their sandbox off only where it can't work
- 5b8cd40 feat(devsbd): add userns check so the host can tell from inside a container whether a browser sandbox can start, and which step blocks it
- 34f6c51 feat(run): create docker sandboxes with a seccomp profile that allows user namespaces, so a browser's own sandbox can start
- 300a457 docs(identity): split the tool environment and /root migration into steps 7-17 with landmarks, so implementers can run them
- 4317d51 docs(status): mark fleet as active
- 283dc54 docs(identity): mark the identity core shipped, leaving the tool environment and /root migration planned with known limitations listed
- d4442a2 feat(run): create and exec sandboxes by the identity plan so workspace files come out host-owned on every runtime mode
- 50c237c feat(runtime): probe each runtime context's user-namespace mode, cached per context, so the identity plan matches the host it runs on
- 31f22f7 feat(devsbd): add identity apply so the helper can move the adopted account to the host ids without usermod in the image
- d99932b docs(machines): plan a fleet of workers lending capacity to an always-on hub without exposing ssh
- 3ff5371 feat(config): add the identity field and read updateRemoteUserUID as its hint so a sandbox can opt out of host identity
- 0d33dde feat(runtime): add the identity classifier and strategy table so each runtime mode gets one tested user plan
- 80fb208 docs(identity): split the core into commit-sized steps with landmarks so implementers can run it, decisions recorded
- 0066a12 docs(identity): plan migrating /root configs so existing sandboxes survive the switch to host identity
- f5857af docs(identity): plan one user model across runtimes so devcontainer configs stop breaking between rootful, rootless docker and podman
- d03e16d fix(run): create missing feature bind sources under shared volumes
- 9e9b4fd fix(config): mount caches outside /root so a non-root remoteUser can reach them
- 1e52c67 docs(exec): mark resumable exec steps 1-3 shipped, leaving session cleanup planned
- b219a6a feat(machines): reattach a machine exec's session after ssh drops, so a network blip doesn't end the program's terminal
- f8bb5ef feat(exec): run tty execs in helper sessions with --attach/--sessions, so a dropped client can get its process back
- e94c930 feat(devsbd): add pty sessions a client can reattach to, so an interactive exec can outlive its connection
- 2818015 docs(exec): plan resumable interactive sessions so a dropped connection no longer leaks the process

</details>

## 0.8.0

Machines: sandboxes on your other hosts, over ssh, in the same CLI and dashboard, with your ssh-agent relayed only where you allow it. No more half-built sandboxes: an instance is recorded from the moment `run` starts, a failure leaves it listed as `failed` with its error, and Ctrl-C undoes the whole run. Every `run`, `rebuild` and `start` keeps a build log, and the dashboard runs them in the background instead of handing them the screen. `run`, `rebuild`, `start`, `stop`, `rm` and `service rebuild` now run in the host daemon, so a build outlives the terminal that started it, and `-d` leaves it running. The dashboard gets everything it shows from the daemon too.

**Behaviour change: a failed `run` now leaves an instance to `rm`.** Before, only a failing lifecycle command (`postCreateCommand`, …) kept its container, and a run that failed earlier (worktree, image build, container create) left its worktree, branch and services behind with no instance pointing at them. Now every failure keeps a `failed` instance; `devsandbox rm <name>` removes all of it, or `devsandbox rebuild <name>` retries.

```bash
devsandbox rebuild web-4   # retry a failed run
devsandbox rm web-4        # or remove everything it made
```

### Added

- **`machine add` installs devsandbox on the machine.** When the machine has no devsandbox or another version, `machine add` offers to copy this one there (to `~/.local/bin/devsandbox`, or over the old one); `--auto-install` skips the question and is needed off a TTY. A devsandbox in `~/.local/bin` is found even when the machine's login shell doesn't put it on `PATH`. `devsandbox --version` prints the version.

```bash
devsandbox machine add me@my-server --auto-install
```
- **Machines: sandboxes on other hosts, over ssh.** `devsandbox machine add <ssh target>` registers a host running devsandbox (its config roots are offered to pick from, or pass `--config '<path there>'`); `machine ls` shows each one's state, `machine rm` forgets it. Their sandboxes and instances then show in the dashboard next to yours, in a MACHINE column, and every key works on them, terminals included. On the CLI a name is looked up on every machine: one match is used wherever it is, `my-server/test` or `@/test` (this host) picks when it's ambiguous. Verbs run on the machine with its login shell's environment. Your ssh-agent reaches a machine only if you ask: `machine add --agent`, `machine set <name> --agent on|off`, or `a` on the dashboard's Machines tab (`5`, listed while a machine is registered: each machine's target, link state, agent and version) (off by default, takes effect at once), relayed by devsandbox rather than `ssh -A`. A login shell that prints a banner no longer makes the machine unreachable. `exec`, `logs`, `inspect`, `done` and `rename` run there over `ssh`. `--machine <name>` runs a command without a name there (`ps`, `ls`, `stop --all`, …). A machine that's down keeps its last rows, marked `unreachable`. Not yet on machines: VS Code, the Inbox. Adding a machine means trusting it. Details: `docs/machines.md`.

```bash
devsandbox machine add me@my-server
devsandbox run api              # `api` is only defined on my-server
devsandbox exec test            # an instance there: over ssh
devsandbox stop my-server/test  # qualified, when `test` exists here too
```

- **Port forwards into a machine's sandboxes.** `devsandbox port my-server/web 3000` opens a port of an instance on a machine on this host, and `port --machine my-server --service redis 6379` one of its global services. In the dashboard, `p` on a machine's row does the same; the Ports tab lists those forwards with a MACHINE column, and like local ones they're kept by the host daemon and come back after it restarts. Each forward is tunnelled over your own `ssh` to the machine, reconnecting if it drops. A machine's `forwardPorts` stay on that machine: forwards into it are only the ones you ask for here. The machine needs this devsandbox version. Details: `docs/architecture/daemon/forwards.md`, *Remote bridges*.

```bash
devsandbox port my-server/web 3000
devsandbox port --machine my-server --service redis 6379
```

- **Forwards show the listening process without `lsof`.** The process listening on a forwarded port (`node (pid 412)`) now comes from the in-container helper, so it shows in images that have no `lsof`, and on a machine's forwards too. Running instances pick up the new helper when restarted.

- **API: forwards into machines.** `forwards.add` takes `machine` (the forward still binds on this host; `dir` is the config root there), `forwards.list` takes `machines: true` to include them, and forward rows carry `machine`. Details: `docs/reference/api.md`, *Forwards*.

- **API: machines.** `machines.probe|add|list|get|rm`, `roots.list`, a `machine` param that runs a quick call or a verb on a machine, `machines: true` on `instances.watch` (rows tagged `machine`, plus each machine's link state), `instances.resolve` and `sandboxes.list` (every machine's matches), and `found` on `instances.resolve`'s answer. Details: `docs/api.md`, *Machines*.

- **`-d` / `--detach` on `run`, `rebuild` and `start`.** Returns as soon as the instance is registered and prints its name (`run -d --json`: the run record); the build goes on in the host daemon. Follow it with `devsandbox logs --build <name> --follow`, or watch its row in the dashboard.

```bash
devsandbox run -d web --branch fix/login
```

- **API: the verbs as methods.** `run`, `rebuild`, `start`, `stop`, `rm` and `services.rebuild` stream their output and phase over the API, plus `instances.resolve`, `instances.cancel` and `sandboxes.list`. Details: `docs/api.md`, *Verbs*.

- **API: everything the dashboard shows.** `instances.list` takes a `depth` (`disk`, `listing` or `full`, to skip the runtime or just its stats) and also answers `thread_children`. New: `instances.procs` and `instances.signal` (an instance's processes and tracked runs; SIGTERM/SIGKILL one), `instances.buildLog`, `instances.rename`, `instances.done`, `containers.logs` and `containers.inspect` (devsandbox containers only), `sandboxes.get` and `services.get` (a config as written and resolved). `instances.changed` now also fires when an instance is created, removed, renamed, marked done or changes step. Details: `docs/api.md`.

- **API: `instances.watch`.** A client watching a config root gets its snapshot pushed as `instances.snapshot` every 2 s (cpu/mem every 7 s), from one poll shared by every watcher; the dashboard uses it, so two dashboards cost the runtime no more than one. `stop`, `rm` and `services.rebuild` take `detach` (a hang-up leaves them running), `run`, `rebuild` and `start` take `tty` (run on a pty of that size), and `instances.buildLog` takes `ansi` (keep the colours). Details: `docs/api.md`.

- **`status --json` and `ls --json` sandbox rows gain `dispatcher` and `worktree_branch`**: whether the sandbox is a dispatcher, and its resolved `worktree-branch`. Details: `docs/json-output.md`.

- **Build logs.** `run`, `rebuild` and `start` write their whole output, the containers' build and lifecycle commands included, to a log per instance (`~/.local/share/devsandbox/logs/<instance id>/build.log`; the one before is kept as `build.1.log`, and `rm` deletes both). `devsandbox logs --build <name>` prints it; `--follow` keeps printing until the instance is done building. The command's error, if it failed, is the last line. Builds run on a terminal of their own when you're on one (or start them from the dashboard), so docker's progress display and colours show as they used to, live and in the dashboard's build log (`b`), which also scrolls with the mouse wheel. Piped, `logs --build` prints plain text.

```bash
devsandbox logs --build web-4 --follow
```

- **`ps`, `status --json` and the dashboard show where an instance is.** While it's being made, an instance's status is its step (`preparing`, `building`, `creating`, then the lifecycle command running, like `postCreateCommand`), and `failed` when it stopped partway; the dashboard's Detail panel shows the failed step and error. `status --json` rows carry it as `phase` (`{"state": "in-flight", "step": "building"}` or `{"state": "failed", "step": …, "error": …}`), absent once the instance is ready; `ps --json` rows of instances with a container too. Details: `docs/json-output.md`.

### Changed

- **`run`, `rebuild`, `start`, `stop`, `rm` and `service rebuild` run in the host daemon.** The command starts `devsandbox serve` if needed, hands it the work and prints its output as it comes, exiting as before. Closing the terminal, or losing the ssh session, no longer stops a build; Ctrl-C still cancels it (the rollback's output shows, exit 130), and a second one stops it at once. Prompts (the sandbox picker, an ambiguous name, `rm`'s branch question) still happen in your terminal. If no daemon answers, one `warning:` line and the command runs in your terminal as before (on Windows it always does, with no daemon).

- **The dashboard is a client of the host daemon.** Everything it shows comes from `devsandbox serve` and every action goes to it, so it needs the daemon (it starts one when it opens, as before). If the daemon goes away, the last tree stays on screen marked stale with the reason, and actions say the daemon is needed. On Windows, which has no daemon, the dashboard isn't available for now. It no longer runs an autostart pass of its own when it opens; the daemon's covers every config root that has instances.

- **The dashboard no longer takes over the screen for `stop`, `rm` or a service's `rebuild`.** They run in the daemon, and the status line says how they ended, or why not (e.g. `rm` refusing a dirty worktree). `rm`'s question about deleting the branch is a `y`/`n` popup; `esc` removes nothing. Quitting the dashboard while one of them is still going leaves it running.

- **`s` on a stopped instance starts it like `devsandbox start`.** It used to be a bare container start; it now also runs the services, `postStartCommand` and the autostart pass, in the background, with a build log under `b`.

- **Each command runs with your shell's environment.** The daemon runs every request with the caller's whole environment, never its own: `${localEnv:…}` in the config, `SSH_AUTH_SOCK`, `GIT_*`, `DEVSANDBOX_RUNTIME` and `PATH` are those of the shell you typed the command in, even when the daemon was started long ago or by systemd.

- **The dashboard runs `run`, `rebuild` and `start` in the background, through the host daemon.** It no longer steps aside for the build and waits for a key: the command keeps going even if you quit the dashboard, a status line says when it started, and the instance's row shows its step as it goes, `failed` included. When it can't reach the daemon, the status line says one is needed instead. `b` on an instance opens its build log, following it while it builds. `d` on a row still building asks to cancel it; on a failed row it removes the instance, and `s` rebuilds it.

- **The host daemon follows container events.** Instead of listing containers every few seconds, it wakes on the runtime's events and on edits to your config, so the dashboard reflects a change sooner and an idle daemon (kept up by `serve install`) costs next to nothing.

- **Ctrl-C rolls a `run` back.** Cancelling a `run` (Ctrl-C or SIGTERM) removes everything it had made: container, services and network, volumes, worktrees, the branch it created if it has no new commits, and the instance itself. A second Ctrl-C quits at once without cleaning up. A cancelled `rebuild` leaves the instance `failed`.

- **Commands leave an instance alone while it's being made.** `start`, `stop`, `rename`, `rebuild` and `rm` (even with `--force`) refuse an instance whose `run` or `rebuild` is still going and say what it's doing; `start` also refuses a failed one and points at `rebuild` and `rm`. `rebuild --all` and autostart skip both. `exec` works once the container exists, so you can shell into one whose `postCreateCommand` failed. A dispatcher's `devsbd ensure` of such a child fails with a message naming its step instead of starting or recreating it.

### Fixed

- **Copying in the dashboard works in terminals that ignore OSC 52**, such as iTerm2 by default. That covers the dashboard's own selections and copies from apps in its terminal tabs, including tabs on a machine. A dashboard running on your machine now also puts the text on the clipboard itself (`pbcopy`, `wl-copy` or `xclip`).

- **Upgrading devsandbox under a running dashboard or daemon no longer breaks it.** Once the binary was replaced, new terminal tabs, builds and other spawned commands failed until a restart; they now run the new one.

- **A run killed outright shows as failed.** A `run` or `rebuild` killed by SIGKILL, the OOM killer or a reboot used to leave its instance looking half-made or not at all; it now shows as `failed` with `interrupted`, ready to `rebuild` or `rm`.

- **Two `run`s started at once no longer share an instance name.** Both could pick the same default name and build over each other; now the second stops with an error before making anything.

<details><summary>Commits</summary>

- be6fc4a docs(skills): tell agents to add sandboxes to the workspace's config
- c286190 docs(site): frame a sandbox as the stack and one config per workspace
- b14a8d5 docs(site): add a compared-to-docker page
- 686da2d docs(site): cover machine add installing devsandbox and the host clipboard copy
- e0a718b docs(site): make the landing page say what devsandbox is for
- 7917bf1 fix(devsbd): mark a failed bridge done before reporting its outcome, so a caller seeing the failure also sees it dead
- 6a8efb3 fix(tui): also copy through the host clipboard command, since iTerm2 ignores osc 52 by default and dashboard copies (own and relayed from terminal tabs) were lost
- 9c286da fix(machine): find devsandbox in ~/.local/bin off the login path and only warn when it can't be copied, so add works on hosts whose login shell misses ~/.local/bin
- 93d8d20 docs(machine): close the machine-install plan
- 000c807 feat(machine): offer to install devsandbox on machine add
- ad6ff05 feat(machine): let machines.probe and machines.add take a command
- 8865a83 feat(machine): check a machine's devsandbox and copy this binary there
- 649b827 feat(serve): wake the host poll on config edits
- 04fa19d docs(serve): close the runtime-events plan
- ca725cb feat(serve): let container events drive the host poll
- ecf0181 feat(serve): follow the runtime's container event stream
- 048f612 fix: ra hang bug
- 38eb0a5 docs(tui): bring the changelog, selection regions and stale comments in line with the machines tab
- 06af1a0 docs(tui): close the machines tab plan now that the tab and its agent toggle shipped
- 70f0246 feat(tui): let a on the machines tab flip a machine's agent, so relaying keys no longer needs a trip to the cli
- decbcf8 feat(tui): add a machines tab listing every registered machine's link and agent, so the dashboard can show what only machine ls did
- f07511a docs(machines): close the agent plan, record the never-ssh-a decision and the relay's known costs
- 042a430 feat(machines): keep a machine's agent relay up for cli re-runs and drop ssh -A everywhere, so keys reach a machine only when you said so
- e23d074 refactor(config): group implemented devcontainer properties together
- b742fa0 feat(serve): relay the agent to a machine only while it's wanted and its agent is on, and drop ssh -A from the daemon's links
- 79f6766 feat(machine): add a per-machine agent setting, off by default, so forwarding your keys becomes a choice per host
- b5075e4 feat(machines): add an agent relay over the helper's frame protocol, so a machine can get this host's agent without ssh -A
- 7c75b99 fix(machines): skip what a remote login shell prints before the relay's sentinel, so a chatty profile no longer makes the machine unreachable
- 3f9effb docs(plans): plan opt-in agent forwarding over our own relay and a sentinel for noisy login shells
- b27bb92 docs(agents): treat everything as unreleased before 1.0 so plans stop carrying compat work
- d2197ec docs(plans): drop compat and changelog notes from the machines plan, machines are unreleased
- de38c42 docs(plans): plan surviving a noisy remote login shell and opt-in, live-switchable agent forwarding for machines
- a6a0d0e docs(status): plan dropping the host lsof fallback once the helper covers every route
- 18e1892 docs(forwards): record remote forwards as shipped, with their limits, and archive the plan
- f38975b feat(tui): forward a machine's instances and services from the dashboard, with their forwards in the ports tab
- a2ccf7e feat(serve): hold forwards into a machine's instances in the daemon, persisted and dropped with the machine
- f27796e feat(port): forward a machine's instance or global service from the cli, tunnelled over ssh
- d86800a feat(port): add the hidden tunnel command and a remote opener, so a forward's bridge can run over ssh to a machine
- 6b0b55d refactor(forward): open a forward's bridge through a pluggable opener, so a remote one can come from ssh
- d40e4b5 feat(devsbd): answer a forward's listening process from the helper, so it works without lsof and over a remote bridge
- aebbf31 docs(plans): plan remote forwards as an ssh-carried bridge, helper-side process lookup first
- 8e0edaa chore(skills): make orchestrated work keep the docs tree current and close its plan
- 97502e1 refactor(serve): drop dead idle and quiet knobs left from the in-process dashboard
- b2a5e39 docs(comments): drop plan-step tags and describe the daemon-era code as it is
- f2a4a64 docs: point every code and site citation at the new docs tree, and test that they keep resolving
- ac334c9 docs: one status file, an overview and a map; archive shipped plans, drop docs the code outgrew
- 6afcdc5 docs(plans): trim unfinished work into current plans and triage every old doc
- 1f265ea docs(decisions): keep only the decisions that still hold, standalone
- a1f4371 docs(tui): describe the dashboard as a daemon client as built
- ed04e91 docs(inbox): describe the inbox and automations as built, with a verified inbox cli reference
- fc67220 docs(devsbd): describe the helper, its protocol, bridges and ssh-agent relay as built
- 423ce69 docs(serve): describe the daemon as built and verify the api reference against the method table
- 7172a5b docs(instances): describe config, runtimes and instances as they work today, verified against the code
- 25e878d docs: split docs into living reference, decisions and plans so status stops drifting
- 98749d6 docs(machines): document machines across the docs, site and cli skill
- 5647d09 feat(tui): show and act on machines' sandboxes
- dee2e5c feat(cli): resolve names across machines
- 519bb23 feat(machines): forward calls and verbs to a machine
- 2e7a08f feat(machines): held links and the federated snapshot
- 78ba576 feat(machines): machines.toml registry and machine add|ls|rm
- e897bf2 feat(machines): ssh transport, link hello, relay session env and roots.list
- 348d39d docs(site): show stop, rm and build cancel as the dashboard does now
- 4e25f3c docs(serve): describe the daemon-owned host side and the watched snapshot
- e35209d fix(tui): size a build's pty to the build log modal, not the terminal
- 667378a docs(changelog): note the shared poll, pty builds and upgrade fix
- 747f751 feat(tui): watch the root instead of polling instances.list
- 3098829 feat(serve): poll once for every dashboard and push the snapshot
- 686a362 feat(tui): show build logs in colour, replayed as the terminal drew them
- 62cf9ec feat(serve): run build verbs on a pty when the client has a terminal
- 8d341bd fix(tui): scroll the logs, build log and help modals with the wheel
- 5367fcd fix(tui): let stop, rm and service rebuild outlive a dashboard quit
- 27b7209 fix(serve): spawn the binary now at our path, not the replaced one
- 4d9a749 docs(serve): plan the work before machines
- b925e66 docs(tui): describe the dashboard as a client of devsandbox serve
- 7b0544c feat(tui): open instance terminals and :exec through devsandbox exec
- 665323e feat(tui): send stop, rm, s and service rebuild to the daemon
- 7c17dbe feat(tui): ask the daemon for logs, inspect, config, build logs and edits
- 7e7f59c feat(tui): read the instance tree and procs from the daemon
- 3b36501 feat(serve): rename, mark done, signal procs and rebuild services over the api
- b43bcc9 feat(serve): serve procs, logs, inspect, build logs and config views
- 5b3e7b7 feat(serve): serve the dashboard's snapshot over the api
- 710b2df refactor(tui): build the dashboard on unix only
- a3d7919 docs(tui): plan rollout step 4, the dashboard as a pure client
- 4fa528b docs(serve): record the calls on step 3's known limitations
- df0c28e docs(serve): describe the verbs running in the daemon, -d and the caller's env
- 61a1151 feat(serve): adopt verbs a previous daemon left running
- b4ea475 feat(tui): send run, rebuild and start to the daemon and cancel through it
- 6b6fdd7 feat(cli): send run, rebuild, start, stop and rm to the daemon
- 71c0f24 feat(serve): resolve names, cancel builds and ask rm's question over the api
- 0fe841e feat(serve): run run, rebuild, start, stop and rm as daemon requests
- 4360b83 docs(serve): plan rollout step 3, the verbs as daemon requests
- 9762f34 docs(changelog): describe failed instances, build logs and background dashboard builds
- 26ae476 feat(tui): run, rebuild and start in the background with a build-log view
- 19a9d5a feat(tui): show a building or failed instance's phase as its status
- b65237f fix(run): keep a run that fails before its container as failed
- d06e9bd feat(logs): keep a per-instance build log and show it with logs --build
- 2dd4d72 feat(run): roll back a cancelled run and guard verbs against unfinished instances
- 1cfaaa2 fix(run): record the instance first and roll back a run that fails before its container
- ef5f9e6 feat(state): record an instance's in-flight progress
- e9a4ab1 docs(serve): design moving the verbs into the daemon, remote machines and the instance-phase plan

</details>

## 0.7.1

**Critical fix: upgrade if you run more than one instance of the same repo.** A `git worktree prune` or `git gc` inside one sandbox could delete git's records of every other instance's worktree, leaving them with `fatal: not a git repository`. devsandbox now locks the worktrees it creates. After upgrading, run `devsandbox start` once on each existing instance to lock its worktree (safe on a running one), and `devsandbox rebuild` it to also get the `git gc` guard. This release also adds local-folder features and fixes a few host-daemon start and shutdown issues.

```bash
devsandbox start <instance>
```

### Added

- **Local-folder features.** A `features` key starting with `./`, `../` or `/` is a feature folder (`devcontainer-feature.json` + `install.sh`) resolved against the config dir, so a config can ship its own feature without publishing it to a registry. Options, `containerEnv`, `installsAfter`, `mounts`, `privileged` and `entrypoint` work as for OCI features. Editing a file in the folder marks the sandbox's instances as drifted, so `devsandbox rebuild` picks the change up, and `devsandbox ls` warns when the folder or its `devcontainer-feature.json` is missing.

```toml
[template.base.features."./features/toolkit"]
ripgrep = true
```

### Fixed

- **Critical: `git worktree prune` inside a sandbox no longer breaks the other instances' worktrees.** A container sees the repo's worktree records but not the other checkouts, so a prune (or `git gc`) there deleted their records and left each one with `fatal: not a git repository`. devsandbox now locks the worktrees it creates, so prune and gc skip them; existing instances get locked on their next `start`. An instance whose record was already pruned gets a warning on `start` instead; git won't work in it until the record is restored. Containers also get `gc.worktreePruneExpire=never` (after a rebuild for existing ones), so `git gc` leaves worktrees you made yourself alone too. Details: `docs/worktree-locking.md`.
- **`devsandbox rebuild` starts the host daemon, like `run` and `start`.** A rebuilt dispatcher or `inbox = true` instance with no dashboard open and no daemon running had no host, so its `devsbd` control commands exited `75` until some other command started one.
- **An upgrade or `devsandbox serve shutdown` no longer brings back the old daemon.** A dispatcher's child op still running while the daemon shut down could start a fresh daemon from the old binary, which then kept running instead of the new one (or undid the shutdown).
- **The "no host connected" error says how to get one.** Control commands that exit `75` now suggest running any `devsandbox` command (or `devsandbox serve install`) instead of opening the dashboard, which no longer serves them.

<details><summary>Commits</summary>

- 6a9f65a chore(site): add pnpm shot to screenshot built pages
- 029b3ac fix(site): tidy the architecture diagrams' joins and index list
- 23ba27b docs(changelog): note the serve drain race and no-host hint fixes
- 5f1d597 docs(changelog): note that rebuild now starts the host daemon
- 8c2b83e docs(devsbd): point the no-host hint at the daemon, not the dashboard
- 2977de1 fix(serve): never lazy-start a daemon from a dispatcher child op
- 138d46b fix(rebuild): start the host daemon after a rebuild
- 7ae7921 fix(worktree): lock sandbox worktrees so a prune inside a container can't break the others
- 454e99e docs(site): add unlinked /architecture pages for contributors
- 002dda3 docs(features): document local-folder features
- fc97df0 feat(features): support local-folder features

</details>

## 0.7.0

A per-user host daemon now keeps notifications, dispatchers and port forwards working with the dashboard closed, and serves an API that editors, GUIs and the new npm `connect()` client can drive. Sandboxes can keep one Inbox thread per item: a header with a state and buttons, and a conversation of messages, forms and your replies, answered from the dashboard, the new `devsandbox inbox` command or any API client, with events streamed back as they happen. The Inbox becomes a list of what's waiting on you rather than a log, and instances can be marked done instead of removed. VS Code can open straight at a file and line.

### Added

- **A host daemon keeps devsandbox live with the dashboard closed.** `devsandbox serve` is a per-user background process that now owns the connection to every running sandbox's helper: the ssh-agent relay, notifications and desktop popups, dispatcher control commands and port forwards. You don't start it: the dashboard, `run`, `start` and the commands that relay your ssh-agent start it when needed, and it exits 10 minutes after its last user left (a dashboard, a forward, a running dispatcher or `inbox = true` sandbox). A newer devsandbox takes over from an older daemon by itself. `devsandbox serve install` runs it from login as a systemd user unit (Linux) or a LaunchAgent (macOS), for sandboxes the container runtime restarts on boot; an upgrade repoints the installed unit at the new binary, and `serve uninstall` removes it. To keep it from idling without a unit, use `devsandbox serve --keep-alive` or `~/.local/share/devsandbox/daemon.config.toml`. `exec`, `start` and `run` no longer start an ssh-agent bridge of their own: one bridge per container, relaying the agent of whichever session last ran a command. Details: `docs/serve.md`.

```toml
# ~/.local/share/devsandbox/daemon.config.toml
[serve]
keep-alive = true
```

```bash
devsandbox serve install
```

- **Port forwards outlive the dashboard.** Ports-tab forwards and every sandbox's `forwardPorts` now run in the host daemon, so closing the dashboard no longer drops them, and every open dashboard shows the same ones. Forwards you add are saved in `~/.local/share/devsandbox/forwards.toml` and come back on the same host port after a daemon restart or a reboot, until `d` stops them. `devsandbox port` still forwards in the foreground until you stop it.

- **Inbox threads.** A sandbox that declares `inbox = true` can keep one thread per item in the Inbox (a PR, an email to answer). `devsbd thread put` sets its header: a title, a link, a state (`needs-you`, `active` or `done`), a status, the child instance it's about, up to 9 buttons and an optional reply box (`compose`, with a `hint` line under it saying what sending does). A put that changes nothing is ignored (no unread mark, no popup), so a sandbox can simply re-send all its threads on every pass; a desktop popup only fires when a thread enters `needs-you`, and state and status changes show as one-line markers in the thread. `devsbd thread send` adds a message under the header: markdown and key/value `fields` blocks, identified by an id of your choosing, so re-sending the same message is free and sending changed content edits it in place; `devsbd thread withdraw` takes one back. Everything is queued like `notify`, so it works with no daemon running. `devsbd thread rm` drops a thread, `devsbd thread ls [--feed]` lists yours back, messages included. `dispatcher` alone only grants the child commands, so a dispatcher that wants threads declares both. A rejected put or send shows up as an error notification from your instance, with the reason. Full reference: `docs/automations-guide.md`.

```toml
[sandbox.pr-dispatcher]
dispatcher = { spawn = ["web"] }
inbox = true
```

```bash
devsbd thread put --json '{"key":"pr-123","title":"#123 fix login","state":"needs-you","status":"review replies","child":"pr-123","actions":[{"id":"retry","label":"Retry"},{"id":"done","label":"Done","done":true}],"compose":{"hint":"Starts a run with your message"}}'
devsbd thread send --json '{"thread":"pr-123","id":"run-1","blocks":[{"type":"markdown","text":"Addressed 3 of 4 comments, **1 needs your call**."}]}'
```

- **Forms in messages.** A message can carry a form: choice, text and yes/no questions, with defaults (a text default is how you offer a draft for editing). The dashboard pins open forms under the thread's header: `tab` between questions, `space` to pick, `e` to edit a text answer, `enter` to see what will be sent and `enter` again to submit. Half-filled answers are saved as you go, so they survive a restart and show the same in every dashboard. Submitting sends one `submit` event with every answer, defaults filled in, and the thread shows what you answered (`you answered "<title>"` over each `label: value`) where you'll read the owner's reply to it. A question can follow up another (`under`), shown indented under it, and only be asked while one of its options is picked (`when`): a reply text that only matters for "Post the reply" is hidden, not required and sent as `null` when you pick "Don't reply".

- **`devsandbox inbox` answers threads from a shell.** `ls` and `show` (with `--json`) read the Inbox without the daemon; `reply`, `act`, `submit`, `done` and `reopen` answer a thread, named `<owner>/<key>` or by the id `ls` shows. The owner gets the same events as from the dashboard.

```bash
devsandbox inbox ls --view needs-you
devsandbox inbox reply pr-dispatcher/pr-123 "Rebase it first"
```

- **An API for editors and GUIs.** The host daemon serves a JSON-lines API on a unix socket: the Inbox (threads, replies, actions, forms, done/reopen, notifications), instances, port forwards, and change notifications. `devsandbox api --stdio` relays it over stdin/stdout for clients that can only spawn a process; it exits 0 when its input ends and 75 only when the daemon hung up first. The npm package's `connect()` wraps it with typed `inbox`, `instances` and `forwards` methods and events. Whoever can open the socket can act as you on every sandbox, like `docker.sock`. Reference: `docs/api.md`.

```ts
const api = await devsandbox.connect({ name: 'my-tool' });
await api.subscribe(['inbox']);
const [t] = await api.inbox.list('needs-you');
```

- **Thread buttons that act right away.** A button can carry a built-in host action that runs in the dashboard with no round trip: open VS Code on the thread's child (at a file and line), a terminal, its logs, a port forward, a link, or `rm` with the usual confirm. On a stopped child, VS Code, the terminal and the forward start it first (the button says `(stopped)`); logs don't, since a stopped container's log says why it stopped. The target is always the thread's child or the thread's owner itself, never another instance, and there is no arbitrary host command.

- **Events: your answers, back to the thread's owner.** Every other button, a reply, a form submission, marking a thread done and reopening it become events the owner reads with `devsbd events` (JSON lines, each naming its `thread`). `--wait SECS` returns as soon as there's one; `--follow` keeps a stream open and prints each event the moment it happens, with a ping after 30 s of quiet, and a newer follower from the same instance replaces the older one, so two copies of a loop never both act on a click. `--thread KEY` narrows either to one thread. Delivery is at least once: events stay until the owner acks them with `devsbd events ack <id>…` after saving its own state. `devsbd features` lists the newer verbs a helper has (`thread-send`, `events-follow`, …), so a script can check before using them.

```bash
devsbd events --follow
devsbd events ack e-1790900001-3f2a
```

- **Done instances.** An instance marked done keeps its container, worktree and runs, and shows dimmed with a `✓` in the dashboard and `(done)` in `ps`, until you remove it. Mark it with `devsandbox done <instance>`, a thread's Done, or a dispatcher's `devsbd done <key>`; clear it with `devsandbox undone`, `u` on the thread, or a dispatcher's `ensure` reusing it. `devsbd ls`, `ps --json` and `status --json` report `done`. npm: `done(name)` / `undone(name)`, and `done` on instance rows.
- **`d` removes the selected instance in the dashboard.** Like `s`, it acts right away with no prompt: it runs `rm`, which still refuses a dirty worktree and asks before deleting the branch.

```bash
devsandbox done web-pr-123
```

- **`devsandbox vscode --goto` opens VS Code at a file and line.** The path is relative to the instance's workspace folder. It opens (or focuses) the window as before, then has the in-container helper open the file in that window, waiting up to 30 s for it to attach; if that fails, the window still opens and the output says why the line was dropped. In the dashboard: `:code <instance> --goto path:line`.

```bash
devsandbox vscode web-2 --goto src/main.rs:42:7
```

- **Select and copy text with the mouse in the dashboard.** Drag in any pane to select text inside it, without borders or the panes next to it. Releasing copies it to your clipboard (*copy on select*, on by default); with that setting off, `ctrl-shift-c` or `cmd-c` copies it, and so does `ctrl-c` over a selection, for terminals that send that key plain or keep `ctrl-shift-c` for their own copy (Alacritty, GNOME Terminal, kitty and most Linux terminals: there the dashboard tells you `ctrl-c`). The copy goes through your terminal (OSC 52), so it works over SSH and from a container; under tmux, enable `allow-passthrough`. Inbox threads copy as rendered, with bullets, quotes, tables and links as shown and wrapped lines joined back, and dragging past the edge scrolls so a long message copies whole; the config, help and logs views work the same way. `shift`-drag still gives your terminal's own selection. In the integrated terminal, apps that use the mouse (vim, tmux, zidane) now get your clicks, drags and hover, and what they copy to the clipboard now reaches yours (a setting turns that off); in a plain shell you select the output, scrollback included.

- **Dashboard settings.** `?` is now *Settings & help*: the settings on top, toggled with `space`, `enter` or a click (`tab` moves between them), and the key reference below. They are saved per user in `~/.local/share/devsandbox/dashboard.toml`. *copy on select* (on) copies a mouse selection on release; *terminal clipboard* (on) lets apps in the integrated terminal set your clipboard.

### Changed

- **The Inbox shows what's waiting on you.** Side by side: a card list on the left (title, compact age, state/level chip and sender; a selected card gets an accent bar), the selected thread always open on the right, with a `‹ Needs you │ Active │ Done │ All ›` strip above the list stepped by `←`/`→`. The tab count and the yellow `✉N` on instance rows now count threads that need you and unread notifications, not every unread record. In the thread, the header stays pinned at the top (title, the same state and status chip as the card, the child and whether it's stopped, the buttons), open forms sit under it, and the conversation runs newest first, so the newest thing is read first. `enter` moves focus into the thread pane: `1`–`9` run buttons, `r` replies in a box at the bottom of the pane (shown only when the thread takes replies; it wraps, grows to six rows, and the line under it says what sending does; `alt-enter` adds a line), `tab` moves to an open form, `d` marks done, `u` reopens, `o`/`t`/`l`/`p` act on the thread's child, and `enter` opens the link; `esc` steps back. The per-instance grouping and inline folding are gone: a notification's earlier records are listed in the pane. A thread is read when selected and again if it changes while selected; notifications are marked read the same way or when you leave the Inbox after seeing them. `d` on a notification dismisses it and on a thread marks it done; `D` clears notifications only.

- **The dashboard takes more mouse clicks.** Click a tab title to switch tabs. In the Inbox, click a card to select it, a view name to switch views, the thread or its reply box to focus them; the wheel moves through the cards or scrolls the thread.

- **Inbox text is rendered as markdown.** Thread messages, replies and notification bodies show headings, lists, code blocks, quotes, links and tables (aligned when they fit) instead of raw `**` and backticks; titles and statuses get inline code and emphasis. Long lines wrap at word boundaries. Press `m` on a thread to see the source. Control characters from containers are stripped before they are stored or drawn.

- **A newer devsandbox updates the helper in running instances.** Before, a running dispatcher only got new `devsbd` verbs after `devsandbox start`; now the host daemon of a newer devsandbox installs them, so opening its dashboard (or any command that starts the daemon) is enough.

- **The Inbox is stored in `inbox.json`.** It's shared by every dashboard, the host daemon and `devsandbox inbox`. On first use, the notifications of the old `inbox.toml` are carried over; threads from earlier builds aren't (their owners re-send them on their next pass).

- **`devsbd ensure`, `stop`, `rm` and `done` answer JSON.** Each prints one JSON line instead of the bare instance name, so a dispatcher never parses prose: `ensure` gives `name`, `key`, `sandbox`, `state`, and whether the child was `created` or `started`; `stop` gives `state: "stopped"`, `rm` `removed: true`, `done` `done: true`. A script that read the name from stdout reads `.name` now. Errors are unchanged: a message on stderr and a non-zero exit.

- **`rm` cleans up merged branches without asking.** With no flag, `rm` first runs `git fetch --prune origin`, then decides about the branch the worktree has checked out. If every commit on it is already on its remote branch, or the remote branch it tracked has been deleted (a merged PR), the branch is deleted without a prompt. Only a branch with commits that exist nowhere else still prompts, and off a TTY it is kept. Branches you reused with `--branch` follow the same rules now. The default branch (`origin/HEAD`, `main`, `master`) is never deleted. When `rm` deletes a branch, it also deletes the branch `run` created if that branch is an ancestor of it. `--delete-branch` / `--keep-branch` still decide outright.

### Fixed

- **Instances no longer vanish from state while their container stays.** Commands saved the whole state as they had loaded it, so a slow `run`, `rebuild` or `rm` running alongside another command could drop the instance that command had just recorded, leaving its container and worktree behind with no entry. A dispatcher child lost this way blocked its key for good: every `devsbd ensure` failed with `container … already exists but is not in state`. State changes are now applied under a lock to the current file, written atomically. A dispatcher's `ensure` also replaces such a leftover container when it carries that dispatcher's label and its worktree is gone; if the worktree is still on disk, `ensure` refuses and names the worktree, so you can check it for work before removing it on the host.

- **SSH works in a dispatcher's child as soon as `devsbd ensure` returns.** A child that `ensure` had just started had no working ssh-agent for about a second, so a `devsbd exec` right after it (`git fetch`, `git push`) failed with `Permission denied (publickey)`. `ensure` now waits (up to 12 s) for the agent relay of a child it created or started; if it isn't ready by then, its answer carries a `note` saying why.

- **Long commands in the `:` prompt stay visible.** Text past the prompt's width was hidden though it was still run; the prompt now scrolls sideways to keep the cursor in view.

- **A press in the Inbox thread pane no longer grabs the divider.** A press on the pane's first text column started resizing the list/thread split; now only the borders do.

- **The help and logs screens keep the mouse to themselves.** With either open, clicks and the wheel reached the integrated terminal hidden underneath.

- **Apps in the integrated terminal get the mouse and the clipboard.** They never received clicks or drags, and what they copied to the clipboard was dropped.

- **Dismissed notifications no longer come back with several dashboards open.** Each dashboard kept its own copy of the Inbox and saved it over the others', so records dismissed in one reappeared from another, and restarts seemed to add clutter. All dashboards now share one store, so a dismissal in one is gone from all.

- **A notification is no longer lost if the dashboard dies while receiving it.** The container's copy was dropped as soon as the dashboard said it had it, before it was saved; now it's saved first, and resent otherwise.

- **`rm` asks about the right branch.** It used to name the branch `run` created, even after the worktree had switched to or renamed another branch. Now it reads the worktree's current branch before removing it. For instances from before branches were recorded that have since been renamed, the old fallback guessed the branch name from the new name; it now uses the instance's original name.

<details><summary>Commits</summary>

- b0f96a0 fix(state): apply state changes under a lock to the current file
- b006504 feat(inbox): show a submission's answers where the user reads the outcome, and let a form question follow up another (under/when) so a reply for one option no longer reads as a separate question
- b89fb10 fix(dispatch): ensure waits for a child's ssh-agent relay after bringing it up, so an exec right after can use ssh instead of failing with publickey
- 3e997c7 feat(tui): d removes the selected instance instead of marking it done
- cdea7cd feat(inbox): drop the v2 put and event compat so old-shape puts are rejected with a pointer to thread send and compose, and events name only their thread
- 4d10d56 fix(serve): retry a restored forward's saved port for a second before moving it, since a draining predecessor or a forked child can hold it for a moment
- b48e4a9 docs: describe the daemon, owner threads, messages, forms, follow and the inbox cli as they now work, and mark the old threads design superseded
- 4858573 feat(tui): start a stopped child before running its vscode, terminal or forward action and answer dispatcher child ops with json, so thread buttons work on parked children and scripts never parse prose
- ca97a65 feat(inbox): add devsandbox inbox ls|show|reply|act|submit|done|reopen so scripts and terminals can read and answer threads without the dashboard
- 24bd49e feat(inbox): stream owner events with devsbd events --follow, one live follower per owner, so a dispatcher reacts at once instead of long-polling the store
- b6e421e fix(api): report stdin's eof before half-closing the relay's socket, since a fast daemon hang-up was read as the daemon leaving and exited 75
- 1f3a563 feat(inbox): name the event's thread field thread and let devsbd events filter by --thread, keeping key as an alias until the dispatcher moves over
- 619e8b0 test(serve): give the relay test's daemon a 1 s idle timeout since 200 ms flaked under a loaded parallel run
- 07e75b5 feat(tui): pin open forms under the thread header with choice, text and confirm widgets, a draft saved on every change and an enter-to-confirm submit
- e77f363 feat(inbox): add forms to messages with host-kept drafts, a one-shot submission and a submit event with defaults filled, so structured input is data instead of files in the child
- 4866133 feat(tui): pin the thread header and action row, show the feed newest first and the compose hint under the box, so the newest thing is read first and sending says what it does
- 0cb96ec feat(inbox): add devsbd thread send and withdraw for idempotent owner messages with markdown and fields blocks, so explanations live in the feed instead of an overwritten header
- 24e07eb feat(inbox): store threads as a v3 json feed of messages, replies, actions and collapsing markers, since the overwritten message and per-field timeline made threads read backwards
- 1874d60 feat(config): gate inbox threads and events on a new inbox = true sandbox setting so owning threads is its own capability and dispatcher only grants child ops
- a7f45f8 docs(inbox): name feed items by direction (message, reply, action, submission) and make enter confirm a form, since post was ambiguous next to submissions
- 6058656 test(serve): run serve install under the real systemd and launchd
- e16f8fd fix(serve): keep a literal $ in the systemd unit's executable path
- 55e133c docs(serve): record the snapshot, forward-holder and forward-bridge trade-offs as future work so they're revisited deliberately
- 05e4252 feat(serve): persist ad-hoc forwards in the data dir so a restarted or upgraded daemon brings them back on the same host ports
- b044237 feat(serve): start and hand off through the installed unit, repointing it at the newer binary, so an upgrade no longer leaves the managed daemon stopped
- ff8167b feat(serve): read keep-alive from a per-user daemon.config.toml in the data dir so the daemon setting needs no flag
- c36ded7 docs(inbox): record the post-step-10 follow-ups agreed after the daemon review so they're implemented before the content model
- 666641d feat(serve): add serve install|uninstall for a keep-alive systemd user unit or launchagent so runtime-restarted dispatchers find a live host at login
- 685c0e6 feat(api): add the api --stdio relay and a typed npm client so editor extensions and guis can drive the inbox, instances and forwards without socket handling
- 1902817 feat(serve): own port forwards in the daemon and serve them over the api so configured and ad-hoc forwards outlive the dashboard
- 5cc83cc feat(serve): relay ssh-agent through the daemon's one bridge per container and pick the newest live agent a client reports, since per-command bridges duplicated relays and the daemon's inherited agent could be stale
- 29323e7 feat(tui): talk to the daemon through one reconnecting worker so inbox writes, change pokes and container status lines flow through the api and survive a handoff
- e17d1d8 feat(serve): serve a json-lines api for the inbox and instances with change subscriptions so every client acts through one path
- 19ccee0 feat(serve): run bridges, the notify drain, popups and autostart in the daemon so dispatchers keep a live host when no dashboard is open
- f681248 feat(serve): add the devsandbox serve daemon skeleton (socket, start lock, lazy start, version handoff, idle exit) so bridges and the inbox can outlive the dashboard
- 582a8bc refactor(inbox): route every inbox read and write through inbox::ops so the coming daemon api, cli and tui share one code path and produce identical events
- 8299e8d fix(tui): build the inbox chip in one place and show replies in full, since the card hid the status the pane showed and multi-line replies were folded onto one row
- 203b06a fix(tui): wrap and grow the inbox reply box and scroll the : prompt sideways, since text past the box width was invisible though it was still sent
- dc19ab7 docs(inbox): plan the inbox redesign so each step can be implemented and reviewed on its own
- 9c74eba fix(rm): decide on the worktree's current branch and delete merged or pushed ones without asking, since the prompt named the stale recorded branch and merged prs left branches behind
- 69a6cbb feat(tui): copy on select by default again and name ctrl-c as the copy key in terminals that keep ctrl-shift-c, since alacritty and most linux terminals never pass it on
- 99f2025 docs(tui): document dashboard settings, copy keys, terminal clipboard relay and hover, and changelog the mouse fixes found along the way
- 7d5e1dd feat(tui): forward hover to integrated-terminal apps that track all motion, since they got no pointer movement without a button held
- c4c80de feat(tui): add dashboard settings to the ? screen and make copy on select an option, off by default, since copying every selection clobbers the clipboard
- 46954fb fix(tui): relay osc 52 copies from apps in the integrated terminal to the outer clipboard, since the emulator dropped them and copying in zidane did nothing
- c5a8484 docs(tui): plan selection follow-ups (terminal app clipboard, settings, hover), from first use feedback
- c342d45 docs(tui): document mouse selection and let ctrl-shift-c copy it again, since most terminals keep that key for their own (now empty) selection
- ca77669 feat(tui): forward mouse presses, drags and releases to terminal apps that track the mouse and select locally otherwise, since apps in the integrated terminal never saw a drag
- a802bf1 feat(tui): copy whole rendered markdown from a thread, rejoining wrapped lines and autoscrolling past the pane edge, so a long llm message pastes as it was written
- bd1d29d docs(tui): plan mouse text selection, since mouse capture leaves the dashboard with no way to copy text
- abd2a63 chore: more simplifications
- 680db64 chore: simplified README.md
- 5473290 feat(tui): lay out markdown tables in threads as aligned columns when they fit, since llm summaries lean on them
- 4fd02eb feat(tui): render thread and notification markdown with word wrap and a raw toggle, and strip control characters from container text, since dispatcher text is mostly llm markdown
- 9bdbbb4 docs(inbox): plan markdown rendering in threads, since dispatcher text is mostly llm markdown
- 268c006 feat(tui): make the tab bar, inbox cards, view strip and thread pane clickable, like the terminal panel already was
- 44a37c9 perf(mux): shrink per-stream thread stacks to 128 KiB
- a9b93b2 docs(tui): describe the side-by-side inbox, cards, focus zones and reply box
- 16217a6 feat(tui): let the inbox list/thread divider be dragged, so long titles or long threads get the room they need
- 37e8a80 feat(tui): render inbox items as compact two-line cards with a view strip, so the list reads at a glance instead of as a log table
- a572f71 feat(tui): show the inbox list and the selected thread side by side with a reply box in the thread, so reading and answering need no pane switching
- 510ca74 docs(inbox): plan the side-by-side inbox layout with cards and an inline reply box, from first-build feedback
- caeb4a8 test(devsbd): retry the refused-dial check on a fresh port, since a freed ephemeral port can be taken by a parallel test
- 010a60e docs(inbox): document threads, events, done instances and vscode --goto for dispatcher authors and dashboard users
- 0bdab8f feat(vscode): add --goto and use it for the thread vscode action, so a thread can open the draft at the line that needs a decision
- 69462cd feat(devsbd): add vscode-goto, which finds the attached window's extension host and runs its own remote cli as its owner, so the host can open a file at a line
- 069e639 feat(done): let users and dispatchers mark an instance done, so 'I've looked, carry on' no longer means removing the child
- 7fa8d35 feat(inbox): queue user actions and replies as events a dispatcher pulls with devsbd events, so users can answer from the inbox
- 4351ba9 feat(tui): run a thread's host actions on its child or sender from the pane, so looking at the work needs no dispatcher round trip
- fd255fc feat(tui): show the inbox as threads in needs-you/active/done views with a focused thread pane, so the badge counts what waits on the user, not noise
- 7c8d623 feat(inbox): let dispatchers put and remove stateful threads through the outbox, applied idempotently so re-asserting every pass adds no clutter
- d1ae90b feat(inbox): share one locked inbox store across dashboards and ack records only once stored, so dismissed records stay gone and a dying dashboard can't lose one
- 25d2a4d docs(inbox): give archiving on rm a step, it had none
- c05ee41 fix(tui): reinstall a stale helper before spawning a bridge so running dispatchers get new devsbd verbs without a restart
- e0472aa docs(inbox): plan inbox threads so dispatchers can show state, offer actions and take answers instead of re-sending notifications

</details>

## 0.6.0

The config file is now `devsandboxes.toml`, and it can be written in YAML too; an existing `config.toml` is renamed for you. Extra `folders` get their own worktree when someone else owns the checkout, `rm --force` clears out stuck instances, dispatchers can see which branches are in use, and the dashboard opens instantly and keeps its Inbox across restarts while putting far less load on dockerd.

### Added

- **YAML configs.** `devsandboxes.yaml` (or `.yml`) works in place of `devsandboxes.toml`: same keys, `extends` merging and validation, only the syntax differs. A sandbox hashes the same in either format, so converting a config doesn't mark instances for rebuild. Keep one config file per config dir; with more than one, devsandbox stops with an error.

```yaml
sandbox:
  web:
    folder: ../web
    image: mcr.microsoft.com/devcontainers/base:ubuntu
    services: [database]
```

- **`devsbd branches <sandbox>` tells a dispatcher which branches are already checked out.** It prints a JSON list of every branch in a worktree of the sandbox's repo and who holds it: one of the dispatcher's own children, another instance, the base checkout, or a worktree devsandbox doesn't know. It reads git on the host each time, so a `git switch` inside an instance is seen. With `--ahead`, each row also gets the number of commits `origin` doesn't have yet, and local branches that are ahead but not checked out are listed too. A dispatcher can use it to leave alone PRs that someone is working on locally. The sandbox must be in the dispatcher's `spawn`. Running dispatchers pick up the new helper when restarted.

```bash
devsbd branches web --ahead
```

- **`rm --force` (`-f`) removes an instance whatever state it's in.** A worktree with uncommitted or untracked changes is removed anyway, changes discarded, instead of `rm` refusing. A step that fails (a worktree git won't remove, a repo the host refuses to run git in) prints a warning and `rm` carries on, so the instance still leaves the list. Whatever couldn't be removed stays on disk. The branch of a worktree that was left in place is kept. In the dashboard: `:rm --force <instance>`. npm: `rm(name, { force: true })`.

```bash
devsandbox rm --force web-2
```

- **The dashboard's Instances tree has a TYPE column when a sandbox is a dispatcher.** Instances of a dispatcher sandbox read `dispatcher`, the others `-`. Without any dispatcher in the config the column isn't shown.

### Changed

- **The config file is now `devsandboxes.toml`.** An existing `config.toml` is renamed the next time `devsandbox` runs in its config dir (with a notice on stderr), and is read as-is until then. A `config.toml` with no `sandbox`, `template` or `services` table isn't a devsandbox config and is left alone.

- **Inbox times say how long ago a notification came in.** The TIME column reads `just now`, `12s ago`, `5 min ago`, `3h ago`, `1 day ago`, … `6 days ago`, then the date and time (`Oct 2 14:32`) once a notification is a week old. Before, it showed only the time of day, so yesterday's notifications looked like today's. The Detail pane shows the date and time.

- **`folders` entries get their own git worktree when the checkout belongs to someone else.** If an extra folder is a git repo and it's another sandbox's `folder`, or another instance already mounts it, the instance now gets a worktree of it, detached at that checkout's `HEAD`. Before, the instance mounted the live checkout, so the owner switching branches changed what the instance saw. The worktree is kept across `rebuild` and removed by `rm`. Dispatcher children always get one. To keep the old live view for an entry, write it as a table with `worktree = "never"`, or use `"always"` to force a worktree:

```toml
[sandbox.web]
folder = "../web"
folders = { "/workspaces/api" = "../api", "/workspaces/.shared" = { path = "../.shared", worktree = "never" } }
```

- A sandbox's own `folder` now also gets a worktree when another instance mounts that folder directly as a `folders` entry.

- **The Inbox keeps its history.** Notifications are saved in `inbox.toml` next to `state.toml`, so they survive closing the dashboard; `d`/`D` remove them from the file too. A notification with the same `--key` no longer replaces the earlier one: it becomes the head of a thread, with the older ones folded under it (`→` to show them). With more than one instance sending, the Inbox groups them per instance, foldable like the Instances tree. The limit is now 200 notifications per instance (was 50, and 200 overall).

- **`worktree-link` no longer migrates old `shared-files/<sandbox>/` stores.** The automatic move only relinked the instance being run, so every other instance on the same repo was left with dangling links. A link into an old store is now skipped with a warning that shows where the file should go. Move it there, delete the old link, and `rebuild`.

- **The dashboard opens instantly and fills in as the runtime answers.** The tree is drawn from `state.toml` and the config right away, statuses (`…` until then) arrive with the first container listing, and CPU/MEM after that. Before, the dashboard waited about 1.5s for `docker stats` and showed "no sandboxes defined" meanwhile.

- **The dashboard puts much less load on dockerd.** CPU/MEM now refresh every 7s instead of every 2s (statuses still every 2s), the runtime version is asked once, and process lists are only fetched while the Instances tab is open. Instance drift is read from the container listing instead of two `docker inspect`s per instance.

### Fixed

- **Listing containers no longer makes dockerd compute their disk sizes.** Every `ls`, `ps`, `gc`, autostart pass and dashboard refresh asked for container sizes as a side effect of the output format, which spiked dockerd's CPU every 2s while the dashboard was open and made each listing take ~300ms instead of ~20ms.

- **Opening VS Code no longer clears an instance's extensions.** `devsandbox vscode` and the dashboard's `o` read the sandbox config from the current directory, not from the instance's own config directory. Run from anywhere else, the extensions list was rewritten as empty, so VS Code didn't install anything. They now read the instance's own config. If that config still can't be read, the list is left as it was. Instances already hit by this get their list back the next time you open VS Code from the new version.

- **An `rm` that failed partway can be retried.** A worktree an earlier `rm` had already removed made the next `rm` fail too; it is now pruned instead.

- **The dashboard no longer warns about mount sources `run` creates itself.** `shared-volumes` paths and per-instance mount sources that don't exist yet are made by `run`, so a sandbox with no instance no longer shows them as problems.

- **VS Code labels the primary workspace root by its folder name**, matching the extra `folders` roots, instead of the instance name.

<details><summary>Commits</summary>

- 3a63926 feat(config): read devsandboxes.toml (or .yaml/.yml) and rename a legacy config.toml, so the config file is recognizable on its own and can be written in yaml
- b25563f feat(tui): show inbox times as how long ago, then date and time after a week, so older notifications don't pass for today's
- 16e793a feat(tui): accept --force on the :rm prompt so the dashboard can remove instances the cli's rm --force can
- 2b0bb63 feat(npm): let rm pass --force so node callers can remove instances with uncommitted changes or failed teardown steps
- 647b127 feat(rm): add --force so an instance can be removed despite uncommitted worktree changes or failed teardown steps
- aa50d82 docs(changelog): note the dashboard startup, dockerd load and type column changes
- 3aacc06 perf(tui): collect stats every 7s, ask the runtime version once and fetch processes only on the instances tab to cut idle dockerd load
- bff0cf7 perf(docker): list containers with an explicit ps template so the cli stops asking dockerd to compute every container's disk size
- fe376b0 perf(tui): render the tree from state and config before asking the runtime, and read instance drift from ps labels instead of two inspects per instance
- 376bdb6 fix(tui): show the tree right away on startup instead of a false 'no sandboxes' message while docker stats samples
- 092958d fix(tui): size the services column to its content when type is shown so the type column sits beside it, not at the far edge
- 8dcbfd2 fix(tui): stop warning about shared-volumes and per-instance mount sources that run creates before any instance exists
- b0ad91f feat(tui): add a type column to the instances tree so dispatcher instances stand out from the ones they spawn
- e7239b9 fix: update changelog and cleanup plan
- 20d8f6a docs(dispatch): document devsbd branches in the automations guide, design and changelog so dispatcher authors know to check branch holders before acting
- f2a9e43 feat(devsbd): expose the branches op as devsbd branches <sandbox> [--ahead] so dispatcher scripts can call it
- 985f9ef feat(dispatch): add a read-only branches control op so a dispatcher can see which branches are checked out, and unpushed, before touching a PR
- 1a723d4 docs(dispatcher): plan a devsbd branches op so dispatchers can tell which branches are in use
- 2a485c4 fix(vscode): resolve extensions from the instance's config root and keep the registered ones when it can't be resolved, so opening from another directory no longer wipes them
- 11081b9 feat(tui): persist the inbox and thread keyed notifications per instance
- f655b58 fix(vscode): label the primary workspace root by its directory name, so it matches the extra folders instead of showing the instance name
- 3975498 fix(rm): prune instead of remove a worktree a previous rm already removed, so an rm that failed later can be retried
- deb0e1a fix(config): hash folders tables that restate the default like the plain string, so moving an entry to the table form isn't drift
- c2acba2 docs(folders): document per-entry worktrees in the run design doc and changelog so the release notes explain the new default and the never opt-out
- f756796 feat(rm): remove an instance's folders worktrees too, before the primary so an interrupted rm can be retried
- 756df51 feat(run): give folders entries a detached worktree when another sandbox owns or already mounts the checkout, so its branch can't shift underneath the instance
- 435549b feat(run): record folders mounts and decide per entry who owns the live checkout, so a direct extra mount also reserves it from other instances
- 878e1e7 feat(config): accept { path, worktree } folders entries so each extra folder can opt in or out of its own worktree
- 0997d43 fix(worktree): stop migrating old per-sandbox worktree-link stores, since moving the copy left every other instance's links dangling; old links are now reported for a manual move
- 0467ffb docs(readme): lead with a theme-aware logo and a short pitch pointing at the docs site
- c8be397 fix(site): space pages that open on prose from the article divider
- b72fa8d docs(site): install skills via skills.sh in the quick start, style the agent prompt outside examples
- 78d0afd docs(site): lead the quick start with the agent, move the cli walkthrough to going further
- 61b2cdb chore(skills): hide repo-only skills from npx skills add
- e750396 fix(site): center diagram arrowheads on their lines
- 5ffe39b feat(site): pitch the CLI as low-level local tooling on the landing page, so readers see devsandbox can replace docker compose for agent-built stacks

</details>

## 0.5.0

Sandboxes can now start themselves after a reboot and run unattended **dispatcher** scripts that create, drive and clean up their own child instances. Messages from inside containers show up in the dashboard and as desktop notifications. See `docs/automations-guide.md`. `run --json`, a command-less `exec` and exact-name matching make devsandbox easier to drive from scripts and other programs, and the docs now live at [devsandboxes.com](https://devsandboxes.com).

### Added

- **`autostart`**: a sandbox's instances come up once per boot, when the dashboard opens or after your first `devsandbox run` / `start`. A sandbox with no instance yet gets one; dispatcher children are left to their dispatcher.
- **`autostart = "runtime"`**: docker and podman restart the containers themselves at boot (`--restart unless-stopped`), with no devsandbox process needed. Podman also needs `podman-restart.service` enabled. On Apple `container` it behaves like `true`. Changing `autostart` never marks an instance as drifted; the next `start` applies it in place.

```toml
[sandbox.triage]
folder = "../triage"
autostart = "runtime"   # or true
```

- **Boot hook**: new containers run `devsbd boot` on every start, which brings back the helper daemon and, in runtime mode, `postStartCommand` (output in `/run/devsandbox/boot.log`). Containers created before this need `devsandbox rebuild --force` to get it.
- **`devsbd notify`**: any sandbox can send the user a message. It is queued inside the container until a dashboard is open, then shown in the new **Inbox** tab (unread badges on instance rows, `enter` opens an `http(s)` link, `d`/`D` dismiss) and as a desktop notification (`notify-send` / `osascript`).

```bash
devsbd notify --level warn --key pr-123 --link https://github.com/o/r/pull/123 "PR 123 needs you"
```

- **Dispatchers**: a sandbox that declares `dispatcher` can manage child instances through `devsbd`, while the dashboard is open. Children are named `<sandbox>-<key>`, always get their own worktree, are marked `⇠ <dispatcher>` in the TUI, and outlive the dispatcher. Host-side operations log to `<data>/devsandbox/logs/dispatch-*.log`. Exit codes: 75 when no dashboard is connected, 77 when denied.
  - `spawn = ["*"]` means every sandbox in the config root except other dispatchers, and it grants their mounts, docker socket and privileges. Children can never be dispatchers themselves.
  - `max-instances` defaults to 10 and counts stopped children too.
  - `--branch` accepts plain branch names only (`[A-Za-z0-9._/-]`) and is used literally, with no `${…}` expansion.
  - `--env` refuses names that could take over processes in the child: `PATH`, `HOME`, `SHELL`, `LD_*`, `DYLD_*`, `GIT_*`, `NODE_OPTIONS`, `PYTHON*` and similar. Its values are kept across a `devsandbox rebuild` of the child, including when `ensure` recreates a missing container. On an existing child, `ensure --env` replaces the saved values, and every command devsandbox runs in the child (`exec`, dashboard terminals, `devsbd exec` runs, lifecycle commands) uses them from then on, over a same-named `remoteEnv`; already-running processes keep the old ones until a rebuild.

```toml
[sandbox.pr-dispatcher]
folder = "../pr-dispatcher"
autostart = "runtime"
dispatcher = { spawn = ["web"], max-instances = 10 }   # "*" = any non-dispatcher sandbox
postStartCommand = "nohup ./loop.sh >loop.log 2>&1 &"
```

```bash
devsbd ensure web --key pr-123 --branch feat/x   # create or start web-pr-123
devsbd exec pr-123 --detach -- zidane -p "babysit PR 123"
devsbd run logs pr-123 <id> --follow
devsbd ls; devsbd stop pr-123; devsbd rm pr-123
```

- **Runs**: commands started with `devsbd exec` are tracked in the child (id, log, exit status). Follow them with `devsbd run ls|logs|wait`, clean them up with `devsbd run rm` (`--force` kills a running one) and `devsbd run prune --keep N`; the TUI shows a child's last runs under its processes.
- `devsbd` is on `PATH` in containers (`/usr/local/bin/devsbd`).
- **`forwardPorts`**: while the dashboard is open it forwards each running instance's configured ports to `127.0.0.1`, the same way `devsandbox port` does (no container restart). Each instance keeps its host ports across dashboard restarts, and a port already taken moves to the next free one up. A global service's port is forwarded once, however many instances list it. In the Ports tab these rows are marked `(config)`; `d` stops one until the dashboard reopens.

```toml
[sandbox.api]
services = ["db"]
# 3000, "db:5432" as in devcontainer.json; "8080:3000" / "15432:db:5432" pick the host port
forwardPorts = [3000, "8080:3000", "db:5432"]
```

- **`run --json`**: prints one `{"schema": 1, "data": {...}}` document for the new instance (`name`, `instance_id`, `sandbox`, `container`, `workspace`, `folder`, `base_folder`, `worktree`, `branch`; the last two `null` without a worktree). Everything child processes print (image builds, `docker run`, git, lifecycle hooks, autostart) goes to stderr, so stdout parses as-is for programmatic and GUI callers.
- **`exec <name>` without a command** opens a login shell (zsh, else bash, else sh), the same one the dashboard's terminal opens. With neither `-i` nor `-t` given it runs with `-i`, plus `-t` when stdin is a TTY, so it works as is from a terminal or a pty (node-pty); explicit flags are used as given.
- **npm: `execArgv(name, cmd?, { tty, interactive })`** returns `{ file, args }` for spawning `devsandbox exec` yourself (node-pty, `child_process.spawn`) without shell quoting.
- **`rm --delete-branch` / `rm --keep-branch`** answer the "delete branch?" question without prompting, so scripts and other callers without a TTY can clean up the branch `run` created. `--delete-branch` deletes it like answering yes (`git branch -D`, so unmerged commits go too); `--keep-branch` keeps it. Branches `run` reused rather than created are always kept. With neither flag, `rm` still asks on a TTY and keeps the branch otherwise. npm: `rm(name, { deleteBranch })`, where `true` / `false` pass `--delete-branch` / `--keep-branch`.
- **Docs site at [devsandboxes.com](https://devsandboxes.com)**: a quick start, a playable tour of the dashboard, the full `config.toml` reference, the Node API reference, ten worked examples (parallel coding agents, shared and per-instance services, package caches, ssh-agent and `git push`, babysitting pull requests, porting a `devcontainer.json`, …), full-text search (⌘K / Ctrl+K) and this changelog.

### Changed

- **Worktrees reuse existing branches.** `run --branch X`, and a dispatcher's `devsbd ensure --branch X`, no longer fail when `X` exists:
  - a local `X` is checked out as it is;
  - an `X` that only exists on `origin` (a PR head, for example) becomes a local branch tracking `origin/X`, so a plain `git push` updates it;
  - a branch that's already checked out somewhere else gives an error saying where.

  `rm` only offers to delete branches devsandbox created itself.
- New containers use `sh -c '… devsbd boot & exec sleep infinity'` as their command instead of `sleep infinity`, so images need `/bin/sh`.
- `start` sets the container's restart policy from `autostart`, overwriting a policy set by hand.
- While the dashboard is open it keeps a helper connection to every running instance that has the helper, not only when an ssh-agent is being relayed.
- `devsandbox status --json` instance rows include `instance_id` and, for children, `dispatcher`.
- **`rebuild` applies `worktree-include`.** Before, adding a pattern marked instances as drifted, but the rebuild copied nothing. Now `rebuild` copies any missing matching files into the worktree; existing files are never overwritten. A copied file you delete on purpose comes back on the next rebuild, so drop the pattern instead.
- `devsandbox port 3000` (and the Ports tab) moves to 3001, 3002, … when 3000 is taken on the host, instead of a random port.
- A service `ports` entry that gives only the container port (`"5432"`) now gets the same port on the host when it's free, instead of a random one. If the port is taken, the runtime still picks one.
- **An exact instance name wins.** With instances `web` and `web-2`, `devsandbox exec web` (and `rm`, `stop`, `logs`, …) now means the instance `web` instead of an ambiguity that failed off a TTY and prompted on one, including inside a pty. An exact instance id counts too; sandbox and folder names only apply when nothing matches exactly. `exec` now uses the same resolution as the other verbs, so it also accepts an instance's id after a rename.
- **npm (breaking): `run()` resolves with the new instance's record** (`RunRecord`) instead of its name; use `(await run(...)).name` for the old value. It calls `run --json`, so build and autostart output can no longer end up as the "name".
- In the generated VS Code workspace, the main folder is labelled with its directory name (`webcontainer`) instead of the instance name (`webcontainer-sqlite`), like the extra `folders` roots. If an extra root has the same directory name, the instance name is kept. Existing instances pick this up on `rebuild --force`.

### Fixed

- **`rm` on a dirty worktree no longer leaves an instance without its container.** `rm` removed the container, volumes and services first, then `git worktree remove` refused the uncommitted or untracked changes, stranding the instance. It now checks the worktree first and refuses with the list of changes, removing nothing.
- **Keyboard chords like ctrl+m reach apps in dashboard terminals.** In terminals that support the kitty keyboard protocol (kitty, Alacritty ≥ 0.13, Ghostty, WezTerm, foot, iTerm2 ≥ 3.5), the dashboard now turns the protocol on and passes it through to apps inside its terminals that ask for it. zidane's ctrl+m, for example, no longer arrives as Enter. Shells and other apps that don't ask for it get the same keys as before. GNOME Terminal and tmux don't support the protocol, so there ctrl+m and Enter still can't be told apart.
- **The mouse wheel scrolls full-screen apps in dashboard terminals.** It used to scroll only the terminal's own scrollback, which full-screen apps don't have. Now apps that track the mouse (zidane, vim with `mouse=a`, htop) get the wheel directly, and pagers like `less` and `man` get ↑/↓. Shells still scroll their history.
- **Forwarded ports reach servers listening only on IPv6 loopback.** Dev servers told `localhost` (webpack-dev-server, Vite, Node 17+) often bind only `[::1]`, while forwards dialed `127.0.0.1`, so every connection was refused. A loopback dial now also tries the other family (`127.0.0.1` ↔ `::1`). Running instances pick up the new helper when restarted.
- **`worktree-link` works for several sandboxes on the same folder.** The shared copy used to live in one store per sandbox. The base checkout can only link to one of them, so the second sandbox's worktrees got nothing. The store is now per repo: `shared-files/<folder name>-<hash>/`, shared by every sandbox on that folder. The next `run` or `rebuild` moves files from the old `shared-files/<sandbox>/` stores and relinks the base checkout and worktrees. Instances still running on an old store need a `rebuild`. If two old stores held different copies of a file, the one the base checkout linked to wins, and the other stays where it was with a warning.
- **ssh-agent forwarding no longer breaks `run` on macOS + docker in builds without the helper** (`cargo install`). The fallback bind-mounted the Mac's launchd agent socket, which can't cross into the runtime VM, so `docker run` failed with `mkdir …/agent/<instance>.sock: file exists`. It now mounts Docker Desktop / OrbStack's `/run/host-services/ssh-auth.sock` instead. Builds that embed the helper were never affected.
- **`devsandbox port` and the Ports tab work on macOS.** Accepted connections inherited non-blocking mode from the listener there, so every relay read failed with `os error 35` and no forwarded connection got through.
- **0.4.0 never reached crates.io** (the publish step failed on the release archives in the checkout); `cargo install devsandbox` goes straight from 0.3.4 to this release.

### Security

- **Git on the host can no longer run code planted by a sandbox.** Worktree instances mount the base repo's `.git` read-write, so a container could plant hooks or command-running config (`core.fsmonitor`, `core.sshCommand`, filter drivers, `include.path`, ...) that the host's `git worktree add` / `fetch` / `worktree remove` would then run as you.
  - Every git command devsandbox runs on the host now has hooks and fsmonitor turned off.
  - It first checks the repo's local config against an allowlist. If a key could run a command, it refuses and names the key: review it and remove it. `ext::` remotes and object alternates are refused as well.
  - This affects every worktree instance, not only dispatcher children.
- The commands devsandbox runs as root inside containers (helper install, boot file, Apple `/etc/hosts` update, workspace file) use `/bin/sh` with a fixed `PATH`, so they don't depend on the container's `PATH`.
- **Limits on what a container can make the host do:**
  - at most 8 concurrent notify/control handlers per container;
  - output from host-run commands is capped and timed out (5 min for in-child commands, 30 min for dispatch operations, which are killed with their whole process group);
  - desktop popups are rate-limited per instance (3 at once, then one every 10 s), and repeats of the same key within 60 s don't pop up again;
  - the inbox keeps at most 50 entries per instance (200 overall);
  - `devsbd run ls` lists only the newest 50 runs and shortens long command lines.

<details><summary>Commits</summary>

- c0af00e feat(site): add a changelog page rendered from CHANGELOG.md
- d70eb16 fix(npm): keep execArgv names from parsing as flags, correct exec/run docs
- d5e0884 fix(rm): refuse a dirty worktree before tearing anything down, add branch flags
- 623710f feat(cli): make run, exec and name resolution usable from programs
- 88a16b9 docs(site): add a dashboard tour page that walks through each feature beside a sticky, playable mini dashboard, so readers learn the tui before installing it
- e3d2b28 feat(site): fake the command prompt, port forwards, logs, config explorer and run/stop in the mini dashboard, so the docs can teach every key hands-on
- ef295b7 docs(tui): document kitty keyboard pass-through and wheel routing for integrated terminals
- 47a6a19 docs(tui): correct the pty TERM comment, docker exec does not forward it into the container
- ba99a4f fix(tui): answer xtversion in integrated terminals, since opentui apps like zidane ignore the kitty flags reply until the terminal identifies itself
- 52d9194 fix(tui): send the mouse wheel to integrated-terminal apps that track the mouse or use the alternate screen, which has no scrollback to scroll
- fb9e02d feat(tui): send kitty-encoded keys to integrated-terminal apps that enabled the protocol, so ctrl+m no longer arrives as enter
- 95c6236 feat(tui): emulate the kitty keyboard protocol's flag stacks and queries in the integrated terminal, so apps inside can opt into it
- 0ac6963 refactor(site): extract the mini dashboard into a mountable component, so the docs can host a second one driven from outside
- dd3ad31 feat(tui): enable the kitty keyboard protocol on terminals that support it, so chords like ctrl+m can reach apps in the integrated terminal
- 721b5ab feat(site): make t open a terminal in the landing mini dashboard, split and tabbed like the real one, so the preview shows the feature it advertises
- 7ff786f fix(site): tighten the examples that need no setup and make the pr babysitter readable at a glance
- b126a11 docs(site): trim the pr babysitter example to the new example shape and give its loop a codex variant, so it works with the reader's agent
- f5cb4c1 docs(site): trim the features and devcontainer porting examples to the new example shape, keeping the porting reference tables readers come for
- a1ee4f4 docs(site): trim the port forwarding and vs code examples to the new example shape, and stop calling forwardPorts ignored now the dashboard honours it
- c0d24e9 docs(site): trim the caches and ssh push examples to the new example shape, with the agent picked by the reader on the push one
- 2b6c5ae docs(site): trim the shared and isolated services examples to the new example shape, with the agent picked by the reader on the isolated one
- 06fb312 feat(site): let readers pick their coding agent once and trim the parallel agents example, so examples read short and match the agent they use
- 0e41f55 feat(site): animate the how-it-works section and make the mini dashboard playable, so pressing o shows vs code attaching to a sandbox
- ab6d22b feat(site): how-it-works section with a host/sandboxes/agents diagram next to a mini dashboard, so visitors see how the tool is used
- 59e5404 feat(site): position the landing page as devcontainers for ai agents and drop the devcontainer comparison the audience doesn't need
- b0b5a9b fix: add github icon to link
- edda15a ci(site): move pages deploy into a dispatchable workflow that release calls, so docs-only changes can ship between releases
- 9e23dc4 ci(site): build the docs site on every pr and deploy it to pages on release, so the docs always match what users can install
- 83bd81b fix(site): load sidebar nav styles on every page, so the mobile drawer outside /docs has no bullets or stray chevrons
- 5c0961c docs(config): escape the pipes that truncated the dispatcher row and name the real service/gc commands
- 9400e75 feat(site): 404, og image, one reading order with prev/next and edit links, a link check in the build, and a warning-free build
- 874d74b feat(site): pagefind full-text search behind a ⌘k dialog, so any field, flag or example is one keystroke away
- 6dd530f feat(site): remaining examples, port forwarding, vscode, features, the pr babysit dispatcher and porting a devcontainer.json
- f140d5f feat(site): examples section with one recipe per use case and a copyable agent prompt, starting with worktrees, services, caches and ssh
- 2fc8c4b feat(site): node api reference generated from the npm package's index.d.ts, so the docs follow the published typings
- d127052 feat(site): config reference rendered from the config-toml-spec skill, so the site and the agent skill never drift
- ce29397 feat(site): quick start page, from install to a second worktree instance and the dashboard
- fc10522 feat(site): landing page that pitches devsandboxes as devcontainers multiplied, with a hero that mirrors real run/ps output
- 7454a57 feat(site): scaffold the astro docs site with the prototype's design system, so docs pages can be written against a real shell
- cd577ab feat(port): forward sandboxes' forwardPorts from the tui, keeping each instance's host ports in state so they stay the same across restarts
- 70553ce feat(services): give a bare service port the same host port when it's free, instead of letting the runtime pick a random one
- 043c1de fix(port): clear o_nonblock on accepted sockets, since macos inherits it from the listener and every relay read failed with os error 35
- a0061d2 fix(port): try the other loopback family when dialing, so dev servers bound only on ::1 (node's localhost) are reachable
- 44f357a fix(ssh-agent): mount docker's magic agent socket on macos, since the launchd socket can't cross into the vm and failed docker run
- 5607ad3 fix(worktree): keep worktree-link files in one store per repo, so several sandboxes on the same folder all get the shared files
- fb94fab feat(dispatch): ensure --env replaces a child's saved env and every exec applies it, so new values take effect without a rebuild
- 37fc704 docs(changelog): list the step 13-15 commits
- 9d7efc8 feat(dispatch): devsbd run rm and run prune, so dispatchers can clear runs instead of letting them pile up
- 2608a23 fix(autostart): never start or create dispatcher children at boot, so idle children the dispatcher parked stay stopped
- 54193b6 feat(run): keep --env values in state so rebuilds, including a dispatcher recreating a child, don't drop them
- 57237dc fix(rebuild): copy worktree-include files on rebuild so the drift a new pattern raises is actually fixed by rebuilding
- 2feb352 docs(changelog): unreleased notes for the security hardening and existing-branch worktrees
- d022e5c feat(run): reuse an existing local or origin branch for a worktree instead of refusing, so instances and dispatcher children can work on PR branches
- 36f532a fix(port): look up lsof on the container's PATH again, the --env deny-list already closes the PATH injection and the fixed PATH hid lsof in /usr/local/bin
- e5404ac fix(devsbd): cap run ls to the newest 50 runs and bounded argv/meta reads, so a container user can't make run listings unbounded
- aac1539 fix(dispatch): bound handler threads, child output and runtimes, and rate-limit desktop popups, so a container can't exhaust the host or flood the desktop
- 4c1549f fix(dispatch): deny dangerous --env names, keep children from being dispatchers, cap children at 10 by default and run host root execs with a fixed PATH, so a dispatcher can't gain root in a child or self-replicate
- 11b9f7a fix(dispatch): validate dispatcher branch names and never template-expand them, so a container can't read host env through ${localEnv:…}
- a5948da fix(run): host git runs with hooks and fsmonitor disabled and refuses repos whose local config can run commands, so a sandbox can't execute code on the host through the shared .git
- c59d627 docs(automations): plan security fixes for host git, branch values, dispatcher authz and resource limits
- f44f329 docs(changelog): unreleased notes for automations, and plan steps for the follow-up decisions
- 5c2e49a docs(automations): user guide, architecture and module map for autostart, notify and dispatchers
- b080bf1 fix(autostart): keep the boot's pass when the runtime is unreachable and pin dispatch subprocesses to the parent's backend, found auditing apple container
- 7868cb5 feat(dispatch): tracked runs in child instances (devsbd exec, run ls/logs/wait), so dispatchers can start agents and follow their outcome
- d499764 feat(dispatch): devsbd ensure/ls/stop/rm over a control channel served by the dashboard, failing fast with 75 when no host is attached
- 32a030d feat(dispatch): dispatcher config and host-side control handler that runs ops as logged subprocesses, so a sandbox can safely own child instances
- d5a1f6f feat(tui): inbox tab with per-instance unread badges, so notifications stay reviewable after the status line moves on
- cec26b4 feat(tui): serve devsbd notify streams from dashboard bridges and raise desktop notifications, so container messages reach the user
- 35f2e7c feat(devsbd): notify queues records in a durable outbox and the daemon flushes them to notify-capable hosts, so no message is lost while no host is attached
- c3ae6ce feat(devsbd): boot hook in the container command so runtime restarts bring back the helper daemon and postStartCommand without a host
- 75345d6 feat(autostart): runtime mode sets --restart unless-stopped so docker/podman bring sandboxes back on boot without devsandbox, flipped in place on start
- 9075dec feat(autostart): bring autostart sandboxes up once per boot from the tui or the first run/start, so automations survive a reboot
- 74ff407 docs(automations): step plan, with triggers, per-root boot ids and runtime-mode poststart settled
- 6bb660e docs(automations): design for autostarted sandboxes, notify and dispatcher-driven child instances
- 0442d37 fix(ci): download release archives outside the checkout so cargo publish sees a clean tree

</details>

## 0.4.0

Worktree instances can now bring along the gitignored files a repo needs to run, like `.env` files, instead of starting without them.

### Added

- **Copy gitignored files into new worktrees.** A repo's `.worktreeinclude` file is always honored, and `worktree-include` adds more patterns (gitignore syntax). Matching untracked files are copied from the base checkout into each **new** worktree and never overwrite existing files.
- **Share gitignored files across all instances.** Each `worktree-link` path is moved to one shared copy under `shared-files/<sandbox>/`, and every worktree gets a symlink to it. An edit in one instance shows up in all of them. This also works on Apple `container`, which can't bind single files. Globs work within one path segment (`*` / `?`), and a leading `./` is accepted.

```toml
[sandbox.web]
folder = "../web"
worktree-include = ["fixtures/*.local.json"]   # copied once, per worktree
worktree-link = [".env", "packages/*/.env"]    # one live copy shared by every instance
```

- A `CHANGELOG.md`, which is also used as the GitHub release notes.

### Fixed

- TUI: pressing `s` to start an instance refreshes the list shortly afterwards, so the new state appears right away.

<details><summary>Commits</summary>

- 52da316 docs(changelog): readable release notes with examples, written ahead of release via a release skill
- 9dff820 docs(changelog): backfill changelog and generate it on release so github releases carry notes
- c6925a0 feat(run): one-segment globs and leading ./ in worktree-link
- ebd7200 feat(run): carry gitignored files into worktrees via copy or shared link
- d836a5a fix(tui): when start is pressed, refresh instance list after 500ms
- 7005680 chore(ci): fix warnings reported

</details>

## 0.3.4

On-demand port forwarding, devcontainer features that need privileges or entrypoints (docker-in-docker works now), and a full `config.toml` reference.

### Added

- **`devsandbox port`**: makes a port inside an instance or one of its services reachable on the host, without publishing it when the container is created and without a restart. Forwards reconnect by themselves after the target restarts or is rebuilt. When the image has `lsof`, the command shows which process is listening. Unix hosts only.

```bash
devsandbox port api 3000                      # localhost:3000 -> api's :3000
devsandbox port api 8080:3000                 # bind host :8080 instead
devsandbox port api --service postgres 5432   # api's postgres, via the api container
devsandbox port --service redis 6379          # a global service, no instance named
```

- **TUI Ports tab**: lists active forwards; `p` adds one and `d` removes one. Quitting never hangs on a forward that is still connecting.
- **Privileged features and feature entrypoints.** A feature that declares `privileged: true` now runs the container `--privileged`, and feature entrypoints run at every container start, so features such as docker-in-docker work out of the box. `privileged` can also be set directly on a sandbox. Both are skipped with a warning on Apple `container`.

```toml
[sandbox.infra]
image = "mcr.microsoft.com/devcontainers/base:ubuntu"
[sandbox.infra.features]
"ghcr.io/devcontainers/features/docker-in-docker:2" = {}
```

- **`config-toml-spec` skill**: the complete reference for `config.toml` (every key, merge rules, `${…}` variables), written for both people and agents.

### Fixed

- `${devcontainerId}` in feature mounts resolves to the instance id. Per-instance volumes are deleted on `rm` and kept on `rebuild`.
- A sandbox mount on the same target now replaces a mount inherited from a template, instead of Docker rejecting the duplicate.
- Nested mounts are applied parent-first on every runtime, not only on Docker.

### Internal

- `run.rs` and the TUI `app.rs` are split into per-concern modules. Docker-dependent tests are now required to pass on CI.

<details><summary>Commits</summary>

- ff124fb fix: don't specify the model on the skill
- e45afbd docs: fix broken rustdoc intra-doc links
- 75e1732 refactor(tui): split app.rs into per-concern modules
- 704bbaf refactor(run): split run.rs into per-concern modules
- 155b3de fix(features): resolve ${devcontainerId} and reap per-instance volumes on rm
- 4f1512c feat(features): run feature entrypoints at container start
- 7fe0e4f feat(config): honor sandbox-level `privileged` instead of ignoring it
- feb8ec7 feat(features): honor feature `privileged` so docker-in-docker style features work
- facce5f fix(run): order mounts parent-first before handing them to the runtime, since only docker sorts nested mounts itself and that is undocumented
- c060d7c docs(skills): add a config-toml-spec skill as the full config.toml reference, so users get one accurate source and devsandbox-cli stops carrying a drifting copy
- a71ea70 fix(run): let a downstream mount on the same target replace an inherited template mount, since only feature mounts could be overridden and docker rejected the duplicate target
- aa37f71 test(ci): build the devsbd helper and run the whole workspace on ci, and gate docker/helper tests behind #[docker_test] so they skip locally but fail on ci instead of silently passing
- 2d1bb66 docs(repo): drop references to internal project names from docs and test fixtures
- e7c0d57 test(devsbd): retry the prefer-port test with a fresh port when a parallel test grabs the released one first
- 6df4d8b test(devsbd): retry the embedded helper exec on etxtbsy, since parallel tests' forks can briefly inherit the just-written binary's write fd
- 8bee843 docs(port-forwarding): document the forwarding protocol, flow control and caps routing, plus the port command and ports tab, so docs match what shipped
- fdcf7e7 feat(tui): run ports-tab forwards on a worker thread that owns them, and make forward teardown prompt so quitting never hangs on a handshake
- 5ef2538 feat(tui): add a ports tab with a port prompt and p/d shortcuts so forwards can be requested and listed from the dashboard
- cea5d40 feat(port): show which process listens on a forwarded port via lsof when the image has it
- dfe7777 feat(port): add a foreground devsandbox port command that forwards instance or service ports until ctrl-c
- f1e6783 feat(port): resolve forward routes to an instance, a service via a running instance, or the service container itself, re-evaluated on every reconnect so restarts and rebuilds heal
- 07e5a0f feat(devsbd): add the host forwarder engine that listens locally and tunnels each connection through a self-healing bridge
- 81de9a5 feat(devsbd): dial forwarded connects in the daemon and negotiate caps end to end so forwards only run against capable helpers and agent-less bridges never take ssh-agent routing
- 9328728 feat(devsbd): add per-stream credit flow control, half-close and host-initiated streams to the mux so bulk forwarded traffic can't stall other streams or the keepalive
- 2cc5523 refactor(devsbd): let mux streams be tcp as well as unix sockets so forwarded ports can reuse the stream routing
- 95a1904 feat(devsbd): add connect/window/eof/caps frames and close reasons so port forwarding can land without a protocol version bump
- c038810 docs(port-forwarding): plan on-demand port forwarding over devsbd so dev servers bound to localhost and services are reachable without recreating containers
- a7a3b7b chore(release): keep the readme's pinned download links on the released version
- dc734b1 docs(readme): recommend npm and release archives, which embed devsbd, over the limited cargo install; document the relay as the main ssh-agent path

</details>

## 0.3.3

Release pipeline only: npm packages are now published with npm trusted publishing (OIDC) instead of a long-lived token. No changes to the CLI.

<details><summary>Commits</summary>

- cff095b ci(release): publish to npm with trusted publishing instead of a long-lived token

</details>

## 0.3.2

The npm root package is renamed to **`devsandboxes`**, because npm rejected `devsandbox` as too similar to an existing package. The installed binary is still called `devsandbox`.

```bash
npm i -g devsandboxes
npx devsandboxes --help
```

<details><summary>Commits</summary>

- 53cedc3 fix(npm): rename the root package to devsandboxes since npm rejects devsandbox as too similar to dev-sandbox

</details>

## 0.3.1

The CLI is now published to npm, so a Rust toolchain is no longer needed to install it. Prebuilt binaries ship as per-platform packages (linux x64/arm64, macOS arm64, windows x64), and the package also has a typed Node API.

> The root package was renamed to `devsandboxes` in 0.3.2; install that version or later.

<details><summary>Commits</summary>

- 86df202 feat(npm): publish the cli to npm with per-platform binary packages and a typed node api, so npx devsandbox works without a rust toolchain

</details>

## 0.3.0

ssh-agent forwarding no longer needs a socket bind mount. A small static helper (`devsbd`) is embedded in the release binaries, installed into each container, and relays the host agent over `exec` stdio. This works on every runtime, including Apple `container`, and keeps working when the host agent socket changes.

### Added

- **Relayed ssh-agent forwarding** through the embedded `devsbd` helper, used by default. Relays detect wedged connections with keepalives and handshake timeouts, and restart the daemon if the container was restarted outside devsandbox. `git` over ssh works inside `postCreateCommand` and the other lifecycle commands.
- **`devsandbox vscode <name>`** attaches VS Code to an instance from the CLI, using the same launch path as the TUI's `o` key.

```bash
devsandbox vscode web
```

### Changed

- Release archives (and later the npm packages) embed the helper. `cargo install` builds don't, and fall back to the bind mount, which works only on Linux docker/podman.
- The TUI manages ssh-agent bridges on a worker thread, so the dashboard never blocks on them.

<details><summary>Commits</summary>

- 3401365 docs(readme): say release binaries embed the helper now that the release job builds it
- 0529cde fix(run): give lifecycle commands the forwarded ssh-agent so ssh git operations in setup commands work
- 45e7b2b chore(release): build and embed the devsbd helpers in release binaries, and stop excluding src/devsbd from the published crate
- afc6ddc docs(devsbd): plan the release helper job and agent access for lifecycle commands
- 8ec0e6b chore(devsbd): fail ci builds that lack the helper, keep helper-less builds incremental, and catch a stale embedded helper in tests
- 66be187 refactor(tui): own ssh-agent bridges on a worker thread so reconciling never blocks the dashboard, and back off on version mismatch
- a8071fc feat(devsbd): let the bridge start a missing daemon so containers restarted outside devsandbox keep their relay
- bc882e8 feat(devsbd): detect wedged relays with keepalive and a handshake timeout so agent requests can't hang forever
- 304bef7 feat(devsbd): leave room in the wire protocol for additive changes and bound what a container can make the host do
- 8012eb8 feat(devsbd): make the relay the default ssh-agent path so forwarding survives agent rotation and needs no socket mount
- 56e49d8 docs(devsbd): plan relay-first forwarding and the helper hardening found in review
- 7e5a8b0 feat(devsbd): relay the host ssh-agent through a helper daemon and stdio bridges so forwarding needs no socket mount
- 4d6f29d docs(agents): run workspace tests so the devsbd helper crate is checked too
- 9e89b74 feat(devsbd): add the shared host<->helper frame protocol so both sides decode one wire format
- 95ec425 feat(devsbd): install the helper on run/start so containers carry the build matching the cli
- 3681527 feat(devsbd): embed a static in-container helper so relays work on every runtime without network or file binds
- 2a522c5 docs(devsbd): plan an embedded in-container helper for host<->container relays
- 8840709 feat(vscode): add `devsandbox vscode` command to attach vs code from the cli, sharing the tui's launch path

</details>

## 0.2.4

Fixes the Windows build, which broke the 0.2.3 release: 0.2.3 has no published binaries, so this is the first release that ships its changes. Also clarifies the docs.

<details><summary>Commits</summary>

- b7449fc fix: clarify docs
- fffd63e fix: windows build

</details>

## 0.2.3

ssh-agent forwarding, worktrees that start from the remote's default branch, and process signalling from the dashboard.

> This tag never got a GitHub release (the Windows build failed); its changes shipped in 0.2.4.

### Added

- **ssh-agent forwarding.** The host `SSH_AUTH_SOCK` reaches every instance through a per-instance symlink mount, and `start` re-points it before the container starts. Forwarding therefore survives reboots and re-logins without a rebuild. `exec` sets `SSH_AUTH_SOCK` on every session. `rm` removes an instance's link and `gc` removes orphaned ones.
- **Worktrees start from the remote's default branch.** Instead of branching from whatever is checked out in the base repo, `run` fetches `origin` and branches from `origin/HEAD` (or `main`/`master`), without touching the base checkout. Use `run --base` or `worktree-base` to pick a different start point.

```toml
[sandbox.api]
folder = "../api"
worktree-base = "origin/develop"
```

- **TUI process rows can be signalled**: `t` sends SIGTERM and `K` sends SIGKILL to the selected pid. `x` closes an exited terminal where it is.

### Fixed

- Process listings use pids from the container's namespace, so signals reach the right process. Images without `ps` fall back to `docker top` and are shown as not signalable. The listing no longer includes its own `ps` process.

<details><summary>Commits</summary>

- 1c56b2f feat(run): start worktrees from a fetched origin default branch
- 5d339f3 fix(runtime): drop the self ps row from process listings
- f4a3737 feat(docker): fall back to docker top when the image lacks ps
- d6a6896 fix(docker): list container-namespace pids so signals hit the right process
- b72d8ff feat(tui): make process rows signal-only (SIGTERM/SIGKILL)
- 140977f feat(tui): close exited terminal with x in place
- 300e420 feat(gc): reap ssh-agent links; rm drops its own
- a9a8cd2 feat(start): re-point ssh-agent symlink before container start
- d28302d feat(exec): inject SSH_AUTH_SOCK on every exec
- 7255429 feat(run): forward host ssh-agent via per-instance symlink mount
- 9d77713 docs(ssh-agent): plan agent forwarding via re-pointable symlink mount

</details>

## 0.2.2

Renames no longer lose per-instance state, feature mounts are applied, and `rebuild --force` is added.

### Added

- **`rebuild --force`** recreates an instance even when no drift is detected. Use it to pick up devsandbox-side changes that the config hashes can't see.

```bash
devsandbox rebuild web --force
devsandbox rebuild --all --force
```

- **Feature-declared mounts are applied**, such as the host docker socket from docker-outside-of-docker. A sandbox mount on the same target overrides the feature's, and mounts the host can't satisfy are skipped with a warning.
- **Persistent instance ids.** Everything tied to an instance (`${instance}` mounts, worktree dir, shell history, isolated services) is keyed by an id that never changes, so renaming an instance is purely cosmetic.
- TUI prompt completion is driven by the same spec table as parsing, so every flag completes (including `rebuild --force`).

### Fixed

- Shell history survives in VS Code terminals: `HISTFILE` is pinned in the rc files, not only in the container env.
- `rename` requires the exact instance name and no longer hangs the TUI.
- Missing instances can be rebuilt from the TUI.

<details><summary>Commits</summary>

- ad8c40b fix: make sure the subagent has a model specified
- 947a512 docs(agents): note spec.rs in the tui module map
- 60676c6 feat(tui): spec-driven tab completion; rebuild --force completes
- 8fc0f0f refactor(tui): drive prompt parsing from the spec table
- b1aa1d9 feat(tui): declarative command spec table for the prompt
- 65a5377 docs(naming): drop plan- prefixes/suffixes, add tui prompt spec plan
- a12f65c feat: add a --force flag to rebuild to be able to account from devsandbox changes
- a9c8efa fix(tui): missing instances can now be rebuilt
- d85edd5 feat(state): persistent instance_id so rename never moves per-instance state
- 73d8025 feat(features): honor feature-declared mounts
- 4fa1783 fix(run): pin HISTFILE in the rc files, not just container env
- 8d62bbd fix(rename): require exact instance name and never write stdout in the tui
- f9db061 refactor(features): drop unused cache_dir method
- d0ff413 chore(cargo): exclude release.sh, .agents, .github from crate

</details>

## 0.2.1

Packaging only: the crate gains a description and the MIT license so it can be published on crates.io, and docs are excluded from it.

```bash
cargo install devsandbox
```

<details><summary>Commits</summary>

- 9c03b41 chore(cargo): add description, mit license, exclude docs from crate

</details>

## 0.2.0

Instance lifecycle commands (`start`, `stop`, `rebuild`, `rename`), an integrated terminal in the dashboard, JSON output for scripts, drift detection for dockerfiles and services, and Apple `container` support.

### Added

- **Separate lifecycle verbs.** `run` always creates a fresh instance. `start` / `stop` resume and suspend existing ones (`--all` for every instance), and `rebuild` (alias `recreate`) applies config changes in place while keeping the worktree, branch and per-instance state.

```bash
devsandbox run web --branch me/login-fix
devsandbox stop --all
devsandbox start web
devsandbox rebuild --all        # recreate every drifted instance
```

- **Integrated terminal in the TUI**: `t` opens a shell in the selected instance (zsh when available, otherwise bash) in its workspace folder. Terminals open as tabs; `[`/`]` cycle between them, `x` closes one, `ctrl-]`/`F12` leaves the terminal, and mouse scrollback works.
- **Machine-readable output.** `status --json` prints the full dashboard snapshot in a versioned envelope, and `ps`, `ls`, `stats`, `inspect` accept `--json` (contract in `docs/json-output.md`).

```bash
devsandbox status --json | jq '.data'
devsandbox ps --json
```

- **Service drift and rebuild.** Editing a dockerfile now counts as drift, for sandboxes and services alike. `service rebuild <name>` recreates a service and rewires running sandboxes without restarting them, and `service ls` lists services like `ls` lists sandboxes. Drifted services are marked in the TUI and can be rebuilt from there.

```bash
devsandbox service ls
devsandbox service rebuild postgres
```

- **`rename`** (CLI and `r` in the TUI), plus **`logs`**, **`inspect`**, **`stats`** subcommands that work the same on every runtime.
- **`shell-rc`**: host shell snippets sourced by the container's `~/.zshrc`/`~/.bashrc`.

```toml
[template.base]
shell-rc = ["rc/aliases.sh"]
```

- **Configurable worktree branch** via `worktree-branch` (supports `${instance}`) or `run --branch`.
- **Apple `container`** is supported as a runtime.
- TUI: coding-agent processes are highlighted in the process tree, and the detail panel shows an agent count.
- A `devsandbox-cli` skill that teaches coding agents to drive the CLI.

### Fixed

- Worktrees are created under the config dir instead of the base repo, and a branch name that already exists is rejected with a clear error.
- The base folder is reused correctly once its direct-mount instance is removed.

<details><summary>Commits</summary>

- 7c5beb0 ci: release on crates.io
- 5bd48a2 docs: document build-hash drift, service rebuild and service ls
- 781f636 feat(tui): surface service drift and rebuild services from the dashboard
- f1bf8b4 feat(services): service ls mirroring ls, sharing the tui's row builder
- e45c31e feat(services): rebuild a service without restarting its sandboxes
- 536dc85 feat(config): hash dockerfile contents so edits register as drift
- 736dfea feat(tui): probe zsh before bash for integrated terminal
- c08fc3d feat(rename): rename instances via r in the tui and a cli verb
- 08cae4e feat: add shell-rc
- 1e3de35 feat: set integrated terminal cwd for workspaces
- 7d6afef docs(json): document the json output contract
- dd7da88 feat(json): --json output for ps, ls, stats, inspect
- 1274c13 feat(status): machine-readable snapshot via status --json
- 5647ba3 refactor(snapshot): extract snapshot collection from tui
- 27dd37e docs(json): plan for machine-readable output
- 9e8386f chore: add support for apple container as fallback
- 33b65e1 docs: commit implemented plan
- e1d0c0e fix(tui): help bar shows t term and the real s verb
- 1781881 feat(tui): wire the terminal into the event loop and mouse
- c5587cf feat(tui): render the integrated terminal panel
- 904856e feat(tui): terminal tabs, focus model and key routing
- f86f54a feat(prompt): flag and branch-value completion for run
- b78ae47 feat(tui): pty session core for the integrated terminal
- 144130c docs(agents): record the conventional-commit format
- 0cb8abb feat(rebuild): add --all for batch drift fixes
- 6777b44 docs(skill): run never reuses an instance
- cdf458f Point drift docs at rebuild instead of rm + run
- 58e1d07 TUI: s on a stopped drifted instance rebuilds instead of bare-starting
- 7e7e3c0 Add rebuild (alias: recreate) to fix config drift in place
- 635ed25 Extract materialize() from run()
- cb9c929 fix: bug with base folder never reused
- 05194eb feat: separate instance lifecycle: run creates, start/stop restart
- f670ac6 Reject a worktree branch that already exists
- ac72c27 Make worktree branch name configurable
- d2678a8 Fix worktree created under base repo instead of config dir
- 44d8c48 cli: add logs, inspect, and stats subcommands
- a3fca98 feat: add skills/devsandbox-cli/SKILL.md skill to teach an agent how to use the tool
- 49facee tui: show on-demand agent count in the instance Detail panel
- 4cc7764 tui: highlight coding-agent processes blue in the process forest
- 04aaf9e docs: add README.md

</details>

## 0.1.1

First release. devsandbox runs devcontainer-style sandboxes directly on docker/podman from one `config.toml`, with no devcontainer CLI and no daemon.

### Highlights

- **devcontainer semantics in TOML.** Sandboxes use devcontainer property names (`image`, `build`, `mounts`, `containerEnv`, `remoteUser`, the lifecycle commands, VS Code extensions…). Unknown keys are a hard error. `extends` composes reusable templates: tables merge, arrays concatenate.
- **Native devcontainer features.** Features are fetched from their OCI registry and baked into a derived image, without the devcontainer CLI.
- **Concurrent instances of one repo.** A second `run` of the same folder gets its own git worktree and branch, so instances never share a checkout. Instance names are deterministic (`web`, `web-2`, …).
- **Services.** Sidecar containers are reachable by name. `scope = "isolated"` (the default) gives each instance its own copy; `scope = "global"` shares one per project. `gc` removes the ones no instance uses.
- **Shared caches and state.** `caches` shares package caches across instances, `persist-shell-history` keeps a per-instance history, and `${sharedVolumes}` / `${instance}` place other state per instance.
- **Config drift detection.** Each container records a hash of its merged config, so an edited config shows up as drift.
- **VS Code.** Attach to an instance as a named workspace, with extra roots from `folders` and `remoteUser` honored.
- **TUI dashboard** (run `devsandbox` with no arguments): a tree of sandboxes and instances with live CPU/memory, a process tree for each instance, a services view, a config explorer (original vs resolved, next to `docker inspect`), logs, and a `:` command prompt with history and completion.
- Static release builds for Linux (musl), macOS and Windows.

```toml
[services.postgres]
image = "postgres:16"

[template.base]
caches = ["pnpm", "cargo"]
persist-shell-history = true
[template.base.features]
"ghcr.io/devcontainers/features/node:1" = { version = "lts" }

[sandbox.web]
extends = "base"
folder = "../web"
image = "mcr.microsoft.com/devcontainers/base:ubuntu"
services = ["postgres"]
postCreateCommand = "pnpm install"
folders = { "/workspaces/shared-lib" = "../shared-lib" }
```

```bash
devsandbox run web             # first instance mounts ../web directly
devsandbox run web             # second instance: web-2, on its own worktree
devsandbox exec -it web-2 zsh
devsandbox rm web-2
```

<details><summary>Commits</summary>

- afb786a fix: remove unused file
- 362f295 gc: reap orphaned shell-history files
- b834316 rm: keep the managed shell-history file
- 415763a fix: now using devsandboxes, this file is no longer needed :tada:
- 020ff66 feat: ${sharedVolumes} and ${instance} mount variables
- 342e928 feat: open sandboxes as named VS Code workspaces via a folders property
- 377c54b fix(test): add connection timeout
- 00eaf4d fix: pin the rust version to the container version
- 4114307 feat: flag sandboxes with no image or build in the dashboard
- 9831fc8 feat: validate config entries in the dashboard and log run errors
- 392d028 docs: switch example sandboxes to native features
- a134871 run: bake devcontainer features into a derived image
- e326c19 features: fetch OCI feature artifacts natively
- cf318d4 config: type the devcontainer features property
- 1b2a410 docs: plan for native devcontainer features support
- 9260620 fix: failing test on local
- a4861d7 Add CI workflow to catch build/test breakage before release tags
- f90232f chore: fix CI release logic
- 155e30b agents: orchestrator and implementer skills
- fab60a2 docs: add the first plans
- f70d803 feat: add basic support for macOS
- ccc958f tui: split accent purple from selection green
- a225787 tui: config modal splits into config | docker inspect panes
- 3569eff tui: process forest under expanded instances
- f259245 stop: first-class command distinct from rm
- f50ec78 vscode attach: honor remoteUser in the name config
- 6b88849 tui: one-key run prefill and VS Code attach from the tree
- 303cae6 tui: instances tab as a sandbox tree
- 7bc7e89 tui: drop plan-step references from UI text and comments
- 6e6b1d3 tui: help overlay, instance logs, header totals, staleness marker
- 5da536e tui: command prompt with history and tab completion
- 012860a tui: config explorer modal with original vs resolved toggle
- 59d3139 tui: services view joined from config, state and docker
- 5b4f6fa tui: live instances view with background docker collection
- 7b48117 tui: dashboard scaffold behind bare invocation
- 6201081 ls: readable table with colors and an empty-state message
- 19acc23 Recursive/list extends, remote+container user, init, workspace vars, caches
- 7469421 Add managed per-instance shell history
- f80ee7c Implement mounts, additive merge, and global/isolated services
- 0a0df68 services: shared per-project network + service containers, add gc
- e415d9a run: deterministic naming, reuse, worktrees, config-hash drift; add rm
- 8f56f9c Add release CI: static builds for linux (musl), macos, windows on version bump
- a1ee668 Type sandbox config to the devcontainer schema and expand runtime support
- 722fe21 Add runtime basics: run, ps, exec, host-side state store
- cad57f9 Add config core: TOML model, extends deep merge, ls command
- 1fd3f93 initial commit

</details>
