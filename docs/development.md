# Development

Building a dev build of `devsandbox`, running it beside (or instead of)
an installed one, and working on the web dashboard. The rules for
changes (docs, comments, commits) are in `AGENTS.md`.

## Prerequisites

- **Rust**, through rustup: `rust-toolchain.toml` pins the toolchain,
  with clippy and the two musl targets the helper builds for, which
  rustup installs on first use. The pinned toolchain has no rustfmt.
  Without the pin's targets (another toolchain manager):

  ```sh
  rustup target add x86_64-unknown-linux-musl aarch64-unknown-linux-musl
  ```

- **Go** 1.21 or later, for the Tailscale sidecar (`devsbts/`): a local
  Go older than `devsbts/go.mod`'s `toolchain` line fetches that version
  on first use under `GOTOOLCHAIN=auto` (its default), and a newer one is
  used as is; `GOTOOLCHAIN=local` disables the fetch.
- **Node and pnpm**, for the web page (`web/`) and the docs site
  (`site/`): the Node version each `package.json`'s `engines` names
  (`web/`: 22.18 or later), and pnpm at the version its
  `packageManager` pins (`pnpm@12.6.0`), through corepack:

  ```sh
  corepack enable
  ```

  A pnpm installed globally or by asdf earlier on `PATH` shadows
  corepack's and fails (`ERR_PNPM_BROKEN_LOCKFILE`, or
  `ERR_PNPM_INVALID_WORKSPACE_CONFIGURATION` in `site/`). Install and
  select the pinned version there (`asdf install pnpm 12.6.0`,
  `asdf set pnpm 12.6.0`), or call it through corepack:
  `corepack pnpm@12.6.0 install`.
- **Docker or podman** for the tests that need a container runtime
  (*Checks*).

## Building

`build.rs` embeds the in-container helper (`devsbd/`), the web page
(`web/`) and the Tailscale sidecar (`devsbts/`) but builds none: each
has its script, run before `cargo build`:

```sh
scripts/build-devsbd.sh   # the helper, both arches, into target/devsbd/
scripts/build-web.sh      # the page, into target/web/dist/
scripts/build-devsbts.sh  # the sidecar, this host's target (or GOOS/GOARCH), into target/devsbts/
cargo build               # target/debug/devsandbox
```

`.cargo/config.toml` points `build.rs` at the three outputs
(`DEVSANDBOX_DEVSBD_DIR`, `DEVSANDBOX_WEB_DIR`, `DEVSANDBOX_DEVSBTS_DIR`;
the release workflow points the helper's at its downloaded artifacts)
and links the musl targets with `rust-lld`: they ship their own CRT
objects, so both arches cross-build from any host without a C toolchain.

Skip a script and the binary embeds what an earlier run left in
`target/devsbd`, `target/web/dist` or `target/devsbts` (stale), or
nothing: without the helper everything helper-based is off (the runtime
treats an empty blob as "helper unavailable",
[helper](architecture/helper/overview.md)), without the page
`serve-web` answers it with a 404 saying how to build it, and without
the sidecar the binary has none
([tailnet node](architecture/web/server.md#the-tailnet-node)). The
sidecar embedded is the one for the target being built
(`target/devsbts/<goos>-<goarch>/`): cross-building needs the script run
with that target's `GOOS`/`GOARCH` first. Rerun
`scripts/build-devsbd.sh` after touching `devsbd/` or a file it shares
through `#[path]`, `scripts/build-web.sh` after touching `web/`, and
`scripts/build-devsbts.sh` after touching `devsbts/`; `cargo build` then
picks the new output up. `DEVSANDBOX_DEVSBD_REQUIRED=1`,
`DEVSANDBOX_WEB_REQUIRED=1` and `DEVSANDBOX_DEVSBTS_REQUIRED=1` make a
missing helper, page or sidecar a build error (the sidecar's only for a
target that has one); CI and releases set all three.

A no-change build recompiles nothing. `build.rs` never watches a missing
path (`rerun-if-changed` on one is always stale): a missing helper arch
dir, page dir or sidecar target dir is created empty and watched
instead, rather than an ancestor like `target/` that every build
modifies. It rewrites an output
only when its bytes differ (`write_if_changed`), as a write bumps the
mtime `include_bytes!` fingerprints, and doesn't recompress a sidecar
whose hash is the one it embedded last.

A release build is `cargo build --release` (`target/release/devsandbox`),
after the same three scripts.

## Running a dev build

Run `target/debug/devsandbox`, not a `devsandbox` installed elsewhere on
`PATH`. Every command talks to the per-user daemon, starting it when
none answers. A daemon running an older build hands off to the rebuilt
binary on its first command: a rebuilt binary counts as newer
([version handoff](architecture/daemon/role.md#version-handoff)). With
the daemon installed as a service (`devsandbox serve install`), the
handoff points the unit at the binary that took over; an installed
`devsandbox` takes it back on its own next command only when it is newer.

For a throwaway daemon that leaves yours alone, give it its own
directories: the socket dir (`$XDG_RUNTIME_DIR`, else the state dir),
the state dir (`$XDG_STATE_HOME`: `serve.log`), the data dir
(`$XDG_DATA_HOME`: `state.toml`, `daemon.config.toml`, paired web
devices), the config dir (`$XDG_CONFIG_HOME`: where a lazy start looks
for an installed systemd unit, which a handoff would point at the dev
binary), the cache dir (`$XDG_CACHE_HOME`: the package store) and
`HOME`, which the others fall back to (and where launchd's unit is). Keep the path short: a
unix socket's path is limited to about 100 bytes.

```sh
d=$(mktemp -d /tmp/dsb.XXXX)
export XDG_RUNTIME_DIR=$d/run XDG_STATE_HOME=$d/state XDG_DATA_HOME=$d/data \
  XDG_CONFIG_HOME=$d/config XDG_CACHE_HOME=$d/cache HOME=$d/home
mkdir -p "$XDG_RUNTIME_DIR" "$HOME" && chmod 700 "$XDG_RUNTIME_DIR"
target/debug/devsandbox web status   # starts it
```

A different `HOME` also hides your runtime's settings (docker contexts,
credentials) from that daemon. It exits after 10 idle minutes, never
while its web server runs (`devsandbox web stop`); to end it at once,
`kill` it (`serve.log` in the state dir names its pid), which takes its
`serve-web` with it.

## The web dashboard

The daemon runs the server (`devsandbox serve-web`), started with
`devsandbox web start` ([web CLI](reference/web-cli.md)). Every browser
pairs once per host name: it shows a 6-digit code, approved with
`devsandbox web approve <code>` (`devsandbox web pending` lists the
open requests) or in the TUI's pairing modal.

**Working on the page** (`web/src`, `web/shared`): start the server once,
then Vite:

```sh
target/debug/devsandbox web start           # port 7690; --port N for another
cd web && pnpm install && pnpm dev          # prints its address (http://localhost:5173/ when free)
```

Open the address Vite prints: it serves the page with hot reload, on
localhost only, and proxies `/api/` (the terminal WebSocket too) to the
server, rewriting the page's own `Origin` to the server's, without
which the server refuses writes and terminals; another localhost page's
`Origin` passes through, so the server still refuses it
(`web/vite.config.ts`). The page
pairs as `localhost`, once. A server on another port or host:
`DEVSANDBOX_WEB_URL=http://127.0.0.1:7699 pnpm dev`. The page the binary
embeds changes only with `scripts/build-web.sh` and `cargo build`.

**Working on the server** (`src/web_server/`): after `cargo build`, the
next `target/debug/devsandbox` command (`devsandbox web status` will
do) hands the daemon off to the new binary, which starts its own
`serve-web` from it; the old one stops with the old daemon (the first
start may find the port still held, and retries a second later). Or run
it by hand on a port of its own, outside the daemon; it stays a client
of the daemon's socket, starting a daemon when none answers:

```sh
target/debug/devsandbox serve-web --port 7699 --reach local
```

## Checks

```sh
cargo test --workspace                      # plain `cargo test` skips devsbd/
cargo clippy --workspace --all-targets      # not clean yet: add no warnings
cd web && pnpm check && pnpm test && pnpm build
cd site && pnpm check && pnpm build
```

Tests that need a container runtime or the embedded helper
(`#[test_utils::docker_test]`, `#[test_utils::helper_test]`) skip when
it is missing, and fail when the `CI` variable is set. They run against
the runtime `DEVSANDBOX_RUNTIME` selects (`docker`, `podman`, or
`container` for Apple container). Those marked `docker_test(gvisor)` also
need gVisor on that runtime, and pass as not applicable under Apple
container: `cargo run -- install gvisor --runtime <docker|podman>` sets up
the release CI tests against
([Installing gVisor](architecture/runtimes.md#installing-gvisor)). Those marked
`docker_test(two_runtimes)` (`tests/two_runtimes.rs`) drive the built binary
with docker and podman side by side, whatever `DEVSANDBOX_RUNTIME` says:
they need both to answer. On CI they apply to the `test-podman` job only,
where a missing one fails. A test removes an image with
`test_support::rmi_between_builds`, never a bare `rmi`, and holds
`test_support::no_rmi_during` around a build it spawns itself
(`Backend::run_checked` does for the others): `podman build` looks up the
top layer of every image in the store and fails with `layer not known` when
one is removed under it. `cargo test --test docs_links` checks every `docs/…` path
cited in code and every relative link in the docs.

## CI

`.github/workflows/ci.yml` runs on pushes to `main` and on pull
requests:

- `test` builds the helper, the page and the sidecar (*Building*),
  compiles the suite (`cargo test --workspace --no-run`), installs gVisor
  for docker with the binary this leaves in `target/debug` (`devsandbox
  install gvisor`, run a second time, removed and installed again, so the
  verb is tested on a real engine), then runs `cargo test --workspace`.
  `cargo run` would compile the whole crate once more: without the
  dev-dependencies cargo builds `zstd`, which `build.rs` uses, with another
  profile, and shares nothing downstream of it with the tests. Both `cargo
  test` steps set `DEVSANDBOX_DEVSBD_REQUIRED=1`,
  `DEVSANDBOX_WEB_REQUIRED=1` and `DEVSANDBOX_DEVSBTS_REQUIRED=1`, as
  `build.rs` reruns when one changes: the
  helper-gated tests (*Checks*) have a helper to install, and the binary
  under test embeds the page and the sidecar.
  `DEVSANDBOX_SERVICE_MANAGER_E2E=1` runs `tests/service_manager.rs`,
  which needs a systemd user manager; the runner has no login session,
  so `Start a systemd user manager` gets one through `loginctl
  enable-linger`. The job then checks and tests the zidane agent
  extensions (`.zidane/extensions`), whose tests run under bun (`bun
  test`), as zidane runs them.
- `devsbts` runs `go vet`, `go test` and `govulncheck` on the sidecar's
  Go module (`devsbts/`), with the build tags it ships with
  (`scripts/devsbts-tags.sh`): `govulncheck` fails on a known vulnerability
  in code the sidecar reaches, and Dependabot (`.github/dependabot.yml`)
  proposes the module's updates weekly, so its dependencies
  (`tailscale.com` among them) stay tracked. It also builds the sidecar,
  for the Go cache: it shares one with `test` and, finishing first, is the
  job that saves it, and `go vet` and `go test` leave nothing in it that
  the sidecar's own build flags can reuse.
- `test-podman` runs the same Rust suite, without the page or the
  sidecar, under rootless podman as the runner user
  (`DEVSANDBOX_RUNTIME=podman`), the runtime mode `test` can't reach;
  docker-only tests pass as not applicable. It installs gVisor for podman
  the way `test` does for docker. The runner's own docker is up
  too, so this is the job that runs `tests/two_runtimes.rs`. Rootless podman's systemd cgroup manager needs a user
  session, as on a desktop (without one it half falls back to
  cgroupfs), so linger starts one here too. The job is pinned to
  `ubuntu-24.04`: `ubuntu-latest` moves to 26.04 and a newer podman.
- `service-manager-macos` runs `tests/service_manager.rs` (`serve
  install`) under a real launchd, as `test` does under systemd, and
  `tests/host_instance.rs` (`isolation = "none"`, which needs no container
  runtime) on macOS, and the unit tests of a host instance's logins, which
  drive the system's `git` and `git-lfs` through a real listener and
  broker (no `git-lfs` skips that test locally, fails it here). The two
  Linux suites run these too, with the bubblewrap `devsandbox install deps`
  sets up: `test` on Ubuntu 26.04, which loads an AppArmor profile for it,
  `test-podman` on 24.04, where the command does. The 26.04 image comes with
  bubblewrap, so `test` first removes it, with `dpkg` and not `apt-get`:
  the browsers depend on it, and apt would remove them and install the
  Firefox snap, a minute of every run. On your own Linux machine these tests skip without a `bwrap`
  that works.
- `build-windows` builds `devsandbox` on Windows: a release ships a
  Windows binary and most of the code is `cfg(unix)`, so a wrong gate
  shows here rather than when a release tag builds.
- `site` runs `pnpm check`, `pnpm test` and `pnpm build` (which runs
  the internal link check, `site/scripts/check-links.mjs`) in `site/`.
  The site deploys only on release, so this keeps `main` deployable; it
  reads `../Cargo.toml`, `../skills` and `../npm`, so changes outside
  `site/` can break it.

## Releases

`release.sh` pushes a `v*` tag, which runs
`.github/workflows/release.yml`:

- `version` fails unless the tag is `Cargo.toml`'s version and every
  npm package (`npm/devsandboxes`, `npm/platforms/*`) says it as its
  `version` and `optionalDependencies`: `release.sh` bumps them in
  tandem, and this catches a hand-edited drift before anything builds.
  It outputs the version and `git rev-parse --short=12 HEAD`, the hash
  `build.rs`'s `stamp_build` puts in every build's fleet `Hello` (same
  command, same checkout): one value every checked `build` runner is
  held to.
- `devsbd` builds the helper for each arch, as an artifact.
- `build` builds each release target, embedding both helpers
  (downloaded into `DEVSANDBOX_DEVSBD_DIR`, as `<arch>/devsbd`) and,
  except on Windows (`serve-web` is unix-only), the page and the
  sidecar, built for the matrix's `goos`/`goarch`;
  `DEVSANDBOX_DEVSBD_REQUIRED`, `DEVSANDBOX_WEB_REQUIRED` and
  `DEVSANDBOX_DEVSBTS_REQUIRED` make a missing one a build error, so a
  release never ships without it.
  Windows links its CRT statically (`+crt-static`), so the binary needs
  no VC++ redistributable. `DEVSANDBOX_PUBLISHED=1` stamps the fleet
  `Hello` `published` (`stamp_build`): these archives are the release
  assets a fleet member downloads to follow a hub on this version
  (`fleet::update::asset_name`). `Check the fleet stamp` fails the job
  unless the binary's `fleet-hello` is this release's build on the
  matrix's `platform`
  ([fleet: Versions](architecture/daemon/fleet.md#versions)); Windows,
  never a fleet member, skips it.
- `release` downloads the archives outside the checkout (untracked
  files would make `cargo publish` refuse a dirty tree), writes the
  notes with `scripts/changelog-section.sh`, signs `SHA256SUMS` (`Sign
  the checksums`, [signed release
  checksums](architecture/daemon/decisions.md#signed-release-checksums);
  the check builds the committed key's SPKI DER, the ed25519 prefix then
  `release-signing.pub`'s 32 raw bytes, to verify against), publishes
  the GitHub release, then `cargo publish`es.
- `npm` stages each archive's binary into its `npm/platforms/*`
  package (`stage <rust target> <npm platform dir> <archive ext>`) and
  publishes through npm trusted publishing: the registry
  trades the job's OIDC token (`id-token: write`) for a short-lived
  publish token, so there is no `NPM_TOKEN` secret, `setup-node` takes
  no `registry-url` (its generated `.npmrc` expects a token), and npm
  is upgraded (trusted publishing needs 11.5.1 or later). The platform
  packages go first: the root package's `optionalDependencies` pin them
  exactly, so it must never be visible before them. A version already
  published is skipped, so a failed run can be re-run.
- `pages` calls `.github/workflows/pages.yml` once `release` and `npm`
  are done, so the docs deploy only when the binaries and packages
  their install commands point at are live. It grants `pages: write`
  and `id-token: write` itself: a called workflow gets no more than its
  caller job has.

`pages.yml` deploys the site to GitHub Pages, also by hand for
docs-only changes ([site deployment](../site/README.md#deployment)). Its
`deploy` job's `concurrency` (`group: pages`, `cancel-in-progress:
false`) never cancels a deploy halfway: a newer run queues behind it.
