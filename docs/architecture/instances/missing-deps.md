# Missing dependencies

`isolation = "gvisor"` and `"none"` need something on the host that
devsandbox can often install itself. This is how a refusal says so, how
`devsandbox install deps` finds it, and how a start offers it. Read this
before adding something to install or a place that refuses for want of it.
[Why a closed list, and what was rejected](decisions.md#only-known-dependencies-are-installed).

Code: `src/deps.rs` (`Dep`, `Missing`, the report file),
`src/commands/install/config.rs` (`deps`, `offer`),
`src/commands/install/bubblewrap.rs`, `src/commands/install/root.rs`,
`src/tui/app/missing_deps.rs`.

## What can be missing

`deps::Dep` is the whole list. A dep is only named where devsandbox can
install it on this host; anything else is a plain refusal with no offer.

| dep | named when |
|---|---|
| `gvisor-docker` | docker has no usable `runsc`, and `install gvisor --runtime docker` wouldn't refuse (`install::gvisor_installable`) |
| `gvisor-podman` | the same for rootless podman |
| `bubblewrap` | Linux has no `bwrap` in `os_sandbox::BWRAP_DIRS`, and the distribution's own package manager is apt, dnf or pacman |
| `bubblewrap-profile` | AppArmor refuses `/usr/bin/bwrap` on an apt system, no profile of Ubuntu's own is loaded for it, and `/etc/apparmor.d/bwrap` is absent or the file Ubuntu ships |

The checks that refuse a start (`isolation::isolation_on`,
`os_sandbox::Host::ready`) return `deps::Missing`: their usual message plus
the deps, kept through `context`. Its text names `devsandbox install deps`.
A plain refusal says what to do by hand.

## `install deps`

It resolves every sandbox of the config as `run` does (`extends`, the
`runtime` pin) and runs the same check once per need: gVisor on an engine,
or the OS's sandbox unless `os-sandbox = false`. What is missing is listed
first, with the sandboxes it is for. Each installer then shows its plan and
asks, or goes on under `--yes`. A need that can't be met is named with why,
the others are still handled, and the exit status is 1. Nothing needed and
all of it there already both exit 0 and say so.

A hidden `--only <dep>,…` installs those deps without reading the config.
It is what an offer runs. Its values are the names of `Dep`, so clap refuses
any other.

### bubblewrap

One root script, shown whole (`install::root`):

- the package, with `apt-get`, `dnf` or `pacman -S --needed`, never
  `-Sy`, which would upgrade part of an Arch system. The manager is looked
  for in `runtime::FIXED_PATH` and beside its distribution's release file
  (`Manager::among`), so an `apt-get` on a Fedora isn't used;
- on an apt system, the AppArmor profile. Whether it is needed isn't known
  before the package is there, so the script decides: only where
  `kernel.apparmor_restrict_unprivileged_userns` is 1 and Ubuntu has no
  profile of its own for `bwrap`, it installs `apparmor-profiles`, copies
  `bwrap-userns-restrict` to `/etc/apparmor.d/bwrap` and loads it. Another
  file at that path is left alone.

Then the check `run` makes is made again, and the command fails if it does.

## The offer

A refusal comes before anything is made, so the same command can be run
again: `run` checks before it removes an orphan or writes a record, `start`
before the container starts, `rebuild` before the old one is removed.

**On a terminal** (stdin and stderr, no `--json`: `guard::asks`), the
command's own process lists what is missing and runs `install deps --only`
in the foreground, which shows its plan and asks. Once installed, the
command is run or sent again, once (`deps::go_on_once_installed`,
`verbs_client::go_on_once_installed`). Refused again, it only shows the
refusal. The installer's stdout goes to stderr, as `run`'s stdout is the
instance's name.

**Through the daemon**, the verb's subprocess reports the deps in a file
the daemon named, and the answer is the error `missing-deps`
([verbs](../daemon/verbs.md#what-a-refused-verb-needs)). stderr is never
parsed for it.

### In the dashboard

`App::deps_missing` opens a modal with the sandbox, what is missing and
where `sudo` is used. A yes leaves the full screen and runs `install deps
--only … --yes`, which still prints the root script before `sudo` asks for
its password. When it succeeds, the same action is sent once more; when it
doesn't, the status line says so. A no changes nothing. With another modal
open, the refusal is only a status line.

### Not offered

- Without a terminal (`--json`, a dispatcher's child, autostart, the web
  page, an npm client): refused, the message naming the command.
- For another machine, a peer or a placed run: refused, naming the command
  to run there (`verbs_client::install_elsewhere`). Whether a target is
  elsewhere is decided from what this client asked for, never from the
  answer.

Limitations: [status.md](../../status.md#known-limitations)
