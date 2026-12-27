# devsandbox docs

Contributor and agent docs: how the code works today, why, and what's left.
User-facing docs live in `site/` (and the config reference in
`skills/config-toml-spec/SKILL.md`).

## Reading order

1. [architecture/overview.md](architecture/overview.md): the whole system in
   one page, with a link per area.
2. The area doc for what you're touching (below). Each starts with when to
   read it and a `Code:` line.
3. [status.md](status.md): what doesn't work yet, what's planned or parked.
4. The area's `decisions.md` (`architecture/<area>/decisions.md`, or
   `architecture/decisions.md` for cross-cutting rules): before changing
   something that looks deliberate.
5. [development.md](development.md): building, running a dev build, the
   web page's dev loop, the checks.

## Kinds of doc

| folder | holds | rule |
|---|---|---|
| `architecture/` | how each area works | true now; changes in the same commit as the code |
| `reference/` | exhaustive specs | true now; same commit as the code |
| `architecture/**/decisions.md` | the rules that shape an area, each with why and what was rejected | edited in place: a changed rule is rewritten, one that stops holding is deleted |
| `status.md` | in progress, planned, parked, known limitations | the only place for state |
| `plans/explore/` | ideas being explored, direction not agreed | one per topic; moves to `active/` once agreed, deleted if dropped |
| `plans/active/` | work agreed, not done yet | one per topic; once shipped, its decisions go to the area's `decisions.md` and it is deleted (git keeps it) |

## Map

- **Development**: [development.md](development.md)
- **Config**: [architecture/config.md](architecture/config.md)
- **Instances**: [lifecycle](architecture/instances/lifecycle.md),
  [os-sandbox](architecture/instances/os-sandbox.md),
  [missing dependencies](architecture/instances/missing-deps.md),
  [worktrees](architecture/instances/worktrees.md),
  [rebuild and drift](architecture/instances/rebuild-and-drift.md),
  [services](architecture/instances/services.md),
  [images and features](architecture/instances/images-and-features.md),
  [mounts and state](architecture/instances/mounts-and-state.md),
  [identity](architecture/instances/identity.md),
  [profiles](architecture/instances/profiles.md)
- **Runtimes**: [architecture/runtimes.md](architecture/runtimes.md)
- **Daemon**: [role](architecture/daemon/role.md),
  [client-server](architecture/daemon/client-server.md),
  [verbs](architecture/daemon/verbs.md),
  [host poll](architecture/daemon/host-poll.md),
  [forwards](architecture/daemon/forwards.md),
  [feature updates](architecture/daemon/updates.md),
  [machines](architecture/daemon/machines.md),
  [package cache](architecture/daemon/package-cache.md),
  [fleet](architecture/daemon/fleet.md),
  [notifications](architecture/daemon/notifications.md),
  [platform support](architecture/daemon/platform-support.md)
- **Helper**: [overview](architecture/helper/overview.md),
  [protocol](architecture/helper/protocol.md),
  [bridges](architecture/helper/bridges.md),
  [in-container](architecture/helper/in-container.md),
  [ssh-agent](architecture/helper/ssh-agent.md)
- **Credentials**: [broker](architecture/credentials/broker.md),
  [claims](architecture/credentials/claims.md),
  [providers](architecture/credentials/providers.md),
  [login](architecture/credentials/login.md),
  [member CA](architecture/credentials/ca.md),
  [repo fence](architecture/credentials/fence.md),
  [git](architecture/credentials/git.md),
  [gh](architecture/credentials/gh.md),
  [sentry](architecture/credentials/sentry.md),
  [with no container](architecture/credentials/host.md)
- **Inbox**: [model](architecture/inbox/model.md),
  [threads and feed](architecture/inbox/threads-and-feed.md),
  [forms](architecture/inbox/forms.md),
  [views and wire](architecture/inbox/views-and-wire.md)
- **Automations**: [autostart](architecture/automations/autostart.md),
  [dispatchers](architecture/automations/dispatchers.md),
  [user guide](automations-guide.md)
- **Dashboard**: [overview](architecture/dashboard/overview.md),
  [tabs and actions](architecture/dashboard/tabs-and-actions.md),
  [command line](architecture/dashboard/command-line.md),
  [terminal](architecture/dashboard/terminal.md),
  [selection](architecture/dashboard/selection.md),
  [inbox tab](architecture/dashboard/inbox-tab.md),
  [snapshot and json](architecture/dashboard/snapshot-and-json.md)
- **Web dashboard**: [overview](architecture/web/overview.md),
  [devices](architecture/web/devices.md),
  [server](architecture/web/server.md),
  [decisions](architecture/web/decisions.md)
- **CLI prompts**: [architecture/cli-prompts.md](architecture/cli-prompts.md)
- **Reference**: [daemon API](reference/api.md),
  [`devsandbox inbox` CLI](reference/inbox-cli.md),
  [`devsandbox login` / `access` CLI](reference/credentials-cli.md),
  [`devsandbox update` CLI](reference/update-cli.md),
  [`devsandbox web` CLI](reference/web-cli.md),
  [platform support](reference/platform-support.md),
  [Kubernetes concepts](reference/kubernetes.md)
