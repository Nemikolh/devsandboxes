# Helper decisions

The rules that shape the in-container helper `devsbd` — how it ships, talks
to the host, and holds interactive work — each with why and what was
rejected.

## Embedded helper

Static musl `devsbd` binaries (x86_64 and aarch64 Linux) are built apart
from cargo (`scripts/build-devsbd.sh` or CI) and embedded in `devsandbox`
by `build.rs`; a missing blob leaves the helper unavailable so plain `cargo
build` works. Installation writes the binary into a running container
through `exec -i -u root … /bin/sh -c` stdin, a no-op when the recorded
build hash already matches. Mechanism: [overview](overview.md#embedding).

- Why: a relay process must exist in every container, offline, on any distro
  image, and on Apple `container` (no file binds, no `docker cp`); embedding
  version-locks helper and CLI by construction.
- Rejected: downloading in the image (no offline, drifts from the CLI);
  bind-mounting from the host (fails on Apple `container`); `docker cp`
  (not on every runtime); building the helper from `build.rs` (deadlocks on
  the target lock, leaks env, reruns every check, can't work from the
  crates.io tarball).
- Code: `devsbd::embedded`, `devsbd::install`, `devsbd::ensure_recorded`,
  `INSTALL_SCRIPT`

## Dependency-free helper

The `devsbd` crate has an empty `[dependencies]` table (std only, size
profile), and every format it shares with the host is a plain Rust file
included on both sides with `#[path]` rather than a shared crate. JSON the
helper only relays is syntax-checked in the helper and carried opaque; the
host owns the schema. Mechanism: [protocol](protocol.md).

- Why: `devsbd` is copied into every container, so its size is the product;
  serde and a shared crate would cost a lot of it.
- Rejected: serde + a shared crate (the size); checking relayed JSON schemas
  in the helper (would pull in serde and duplicate the host's schema).
- Code: `devsbd::proto`, `devsbd::escape`, `devsbd::notify`,
  `devsbd::control`, `devsbd::bootfile`

## Additive protocol

The frame protocol `proto::VERSION` stays 1: new frame kinds and `caps` bits
are added, a reader skips unknown kinds and ignores unknown bits, and every
addition is gated on a cap or feature. In-container CLI capabilities are
reported apart, by `devsbd features`, from both `version` (build hash) and
the link's `caps`. Mechanism: [protocol](protocol.md#frames).

- Why: a running container keeps the helper it started with while the host
  binary upgrades; a version bump on every change would mismatch every
  running helper until its container restarts.
- Rejected: bumping `VERSION` per change (mass mismatches on upgrade). A
  truly incompatible change would still need a bump, so every addition must
  stay optional.
- Code: `proto::VERSION`, `proto::caps`, `proto::Frame`

## One helper daemon per container

One `devsbd daemon` runs per container, holding a pidfile lock; a starting
daemon of a different build hash asks the holder to quit and takes over
("last start wins", disk always matches the running daemon — the test is
hash *inequality*, not newer, so a downgrade takes over too). The serve
daemon owns the one long-lived host-side bridge per running container;
callers that need it ask with `bridges.ensure` instead of spawning their
own. Mechanism: [in-container](in-container.md#devsbd-daemon),
[protocol](protocol.md#daemon-takeover).

- Why: a container is reached by host binaries of different builds over its
  life; two daemons would fight over the agent and API sockets, and refusing
  the newcomer would leave a daemon serving a binary that no longer matches
  the one on disk.
- Rejected: refusing a different-build newcomer (stale daemon); "newest
  wins" by version compare (a reinstalled older build on disk wouldn't take
  over, leaving a mismatch); per-caller bridges (notify, control and agent
  reports would have no single place to go).
- Code: `devsbd::daemon::take_over`, `serve::host`, `bridges.ensure`

## SSH agent relay

On unix with an embedded helper the host ssh-agent is relayed over the
bridge, never bind-mounted: the in-container daemon serves
`/run/devsandbox/ssh-agent.sock` (0666) and relays each connection to a host
agent chosen per stream. `SSH_AUTH_SOCK` is injected per `exec` at that one
fixed path, never via `run -e`. Builds with no embedded helper fall back to
a re-pointable bind mount. Mechanism: [ssh-agent](ssh-agent.md).

- Why: the private key must never enter the container, and bind-mounting the
  host socket fails on Apple `container`, breaks on agent rotation (new
  socket path), and hits uid mismatches between the socket owner and the
  container user.
- Rejected: bind-mounting `SSH_AUTH_SOCK` (no Apple `container`, breaks on
  rotation, uid mismatch); setting `SSH_AUTH_SOCK` on `run` (wouldn't follow
  a rotated host agent and would leak to processes that shouldn't have it).
- Code: `run::relay_first`, `devsbd::relay_mode`, `exec::ssh_auth_sock_env`,
  `bridge::AgentCandidates`

## Exec sessions

Every tty `exec` into an instance with the helper is a helper session: the
helper's supervisor owns the pty and the command, later clients attach, and
one client holds it at a time (a new attach takes the old one over). A
session ends only when its program exits, when it is ended explicitly, or
with its container — never for being idle. Piped execs, helper-less
instances and service terminals stay plain execs. Mechanism:
[in-container](in-container.md#sessions-devsbd-session-newattachlsrmprune).

- Why: a plain `<runtime> exec -it` was lost when its client went (ssh
  dropped, a tab closed): docker and podman can't re-attach to an exec and
  nothing sends it `SIGHUP`, so a long agent session died on a short outage.
- Rejected: plain runtime execs (unreachable after the client goes); an
  idle timeout (idle can't be told from an agent working unwatched or a
  shell left overnight, which are exactly the sessions worth keeping — an
  opt-in timeout can come later).
- Code: `commands::exec::session_for`, `commands::exec::choose_session`,
  `devsbd::sessions`
