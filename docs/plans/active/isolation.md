# Isolation and runtimes per sandbox

Status: gVisor, then runtime pinning, agreed with the two keys below;
nothing built. For the VM, one per sandbox is agreed, how is proposed; no
container at all is its own exploration ([host-sandboxes](../explore/host-sandboxes.md)).

Every sandbox today gets the runtime's default isolation: runc on
docker/podman (shared kernel), a lightweight VM per container on Apple
`container`. A sandbox running untrusted code or an unsupervised agent gets
the same boundary as one you're editing by hand. And one process talks to
one runtime (`runtime::backend`), so two sandboxes can't use two.

## Goal

A sandbox or template says how strongly it is isolated, and which runtime
it runs on when that matters. A host that can't satisfy it refuses the
`run`, never falls back silently.

| wanted | boundary | on macOS | cost |
|---|---|---|---|
| no container | none: your user, your files | native | none |
| docker, podman | a kernel shared by every container of the engine: the host's on Linux, the engine VM's on macOS | engine's VM | the default |
| gVisor | a userspace kernel per container, on docker or podman | only inside the engine's VM, set up by hand | slower syscalls, memory per sandbox |
| a VM | a guest kernel per sandbox, on the CPU's virtualization | yes | the safest and slowest: a boot, memory and disk per sandbox |

A VM is always one sandbox's own, never shared by two: it keeps the sandbox
from the host and from every other sandbox. Apple `container` is already
that.

## Two keys, not one

`isolation = "docker" | "podman" | "apple" | "gvisor" | "virtualbox" |
"none"` mixes two questions: which engine creates the container, and what
stands between it and the host. gVisor runs on docker *or* podman, so one
key can't say "gVisor, on podman". So:

```toml
[sandbox.web]
runtime = "podman"        # docker | podman | apple; absent: the host's default

[sandbox.untrusted]
runtime = "docker"        # optional
isolation = "gvisor"      # none | gvisor | vm; absent: the runtime's own
```

- `runtime` pins, and claims nothing about safety.
- `isolation` is a requirement on the boundary, the sandbox's own: `vm` is
  one VM for this sandbox.
- A VM's provider (VirtualBox, Lima) belongs to the host that has it, not
  to a config shared with people on other hosts.
- Refused at config load: `isolation = "gvisor"` with `runtime = "apple"`
  or `privileged = true`; `isolation = "none"` with `runtime`.
- Both are hashed: changing either is drift (`rebuild`).

## Runtime pinning

What it takes is not the key but ending "one backend per process".
`backend()` is a `OnceLock` read at about 140 places in 40 files outside
tests, about 15 of them splicing `backend().bin()` into a command line.

- **The instance records its runtime** (`Instance` in `state.rs`), pinned
  or not. Everything acting on an instance asks the instance for its
  `Backend`; `backend()` stays as the default for a new, unpinned one.
  Worth having without the key: today changing `DEVSANDBOX_RUNTIME`, or
  installing docker on a Mac that used Apple `container`, makes existing
  instances look gone.
- **`DEVSANDBOX_RUNTIME`** picks the default only; it never overrides a pin
  or a record.
- **The poll** lists every runtime in use (the default's and the recorded
  ones), each with its own errors, version and event stream. One runtime
  down must not read as its instances being gone, nor hold up the others.
  `RuntimeView` holds one name and version today.
- **Services**: `isolated` ones follow their sandbox's runtime. A `global`
  one can't share a network across engines, so it is keyed by runtime: one
  container per runtime using it, with separate data. `run` says so when it
  makes a second one.
- **Changing the pin** and rebuilding removes the container from the old
  runtime before creating it on the new one. Images are built again; named
  volumes live in the old engine and don't follow, so `rebuild` refuses
  when the instance has some, unless told to drop them.
- **`gc`, `update`, `ls`, `installed`** go over every runtime in use.
- **Placement**: a member's capacity report lists its runtimes, and a
  pinned sandbox is placed only where its runtime is.

## gVisor

`isolation = "gvisor"` is Kubernetes' RuntimeClass analog
([kubernetes.md](../../reference/kubernetes.md)).

- **gVisor is an OCI runtime** (`runsc`): docker runs it with
  `--runtime=runsc` once registered under `runtimes` in
  `/etc/docker/daemon.json`.
- **Docker only for now.** Podman is refused, saying why: `runsc exec` has
  no `--tty`, which podman passes, so no terminal opens. Rootless podman
  also needs runsc's cgroup setup off, repeated at each `start`, and its
  published ports reset.
- **Linux only** (x86_64, arm64, kernel 5.9+). Platforms: systrap (the
  default, best inside VMs), KVM (best on bare metal), ptrace. On macOS
  only by installing `runsc` inside the engine's VM: reported to work on
  Docker Desktop, untested on OrbStack, documented by neither.
- **Apple `container`** already runs a VM per container; `gvisor` there is
  refused, not treated as satisfied (open question below).
- **A probe, a `Backend` capability**
  ([Backend capabilities](../../architecture/decisions.md#backend-capabilities)):
  whether docker has `runsc` registered the way a sandbox needs it, from
  `docker info`'s runtimes. Callers branch on the capability, never on the
  runtime name.
- **Fleet**: the worker policy refuses flags it doesn't know, so it has to
  let this runtime flag through, for `runsc` only (it only adds isolation);
  a worker could later require it for placed work.
- **What runsc changes**: networking is its own netstack by default
  (`--network=host` is the opt-out); GPU support turns itself on when the
  container has NVIDIA devices (`--nvproxy` is a legacy flag) and needs a
  supported host driver ([GPUs](../../architecture/runtimes.md#gpus));
  `runsc checkpoint|restore` exists, which runc can't do for fleet step 14
  ([fleet](fleet.md)).
- **Cost**: CPU-bound work is near native; syscall-heavy work (`git
  status` on big trees, `npm install`, many forks) is noticeably slower;
  each sandbox carries a fixed memory overhead.
- **Kept files need `--overlay2=none`.** By default runsc puts the root
  filesystem under an overlay it drops when the container stops, so
  everything written outside a mount would be gone after `stop` and
  `start`. The registration has to turn that off; docker reports the
  arguments, so a runsc registered without it is refused with the command
  that fixes it.
- **DNS on docker's own networks doesn't work**: docker answers it at
  `127.0.0.11` through iptables rules gVisor's network stack never sees. A
  sandbox with no service is on the default network and unaffected; one
  with services gets their addresses in `/etc/hosts` and real nameservers
  in `/etc/resolv.conf`, as Apple `container` gets its services.
- **Networks only at create**: one connected later is never seen inside.
- **Tried by hand on CI** (docker 28, runsc 20261221): execs with pipes and
  terminals, unix sockets across execs, passed file descriptors, user
  namespaces, binds written with the right owners, published ports, several
  networks, restarts. Starting a process took about 7 times as long, file
  work a little longer, CPU work the same.

## A VM per sandbox

`isolation = "vm"`: one sandbox, one VM, vagrant style. `run` creates it,
`stop` and `start` halt and boot it, `rm` deletes it with its disk. It is an
instance of this host like any other, not a
[machine](../../architecture/daemon/machines.md): same row, same worktree
on the host, same record, no fleet membership, no devsandbox inside.

What gives a sandbox its VM depends on the host, so the config only says
`vm`:

| provider | how | where |
|---|---|---|
| Apple `container` | nothing to add: every container is a VM | Apple silicon, macOS 26 |
| Kata | an OCI runtime, on docker (not podman) | Linux with KVM |
| krun | an OCI runtime, on podman | Linux with KVM |
| VirtualBox | a guest created per sandbox, an engine in it running the one container | Linux, macOS (Intel; ARM guests on Apple silicon) |
| Lima | the same, on the OS's own hypervisor on macOS | macOS, Linux |

- **The first three are small**: the first is an answer to a capability
  question, and Kata and krun follow gVisor's shape, a probe and a flag.
- **VirtualBox and Lima are a guest devsandbox manages**: a base image with
  docker, cloned per sandbox. The sandbox's image, features and container
  user still mean what they do elsewhere, as its container runs on the
  engine in its own guest. The instance's `Backend` is then docker at that
  guest's endpoint, so `exec`, the helper's bridge, forwards and the broker
  work as on any docker. This is what step 5 has to leave room for.
- **Files**: the guest is given the instance's binds and nothing else (its
  worktree, the companion `.git`, its caches), so the host's editor sees
  the files live. `checkout = "clone"` keeps your `.git` out of it.
- **Services**: a sandbox's own run in its VM, beside it. A `global` one is
  outside every VM: refused at first.
- **Cost to measure**: boot time, memory held per sandbox, images pulled
  once per guest unless the base has them, shared-folder speed on big
  trees.

## Rollout

One step is one reviewed commit. Steps 1-4 are gVisor, 5-9 pinning; the VM
comes after, once agreed. The development machine has no runtime, so each
step is checked there with `cargo check` and its own unit tests, and by the
whole suite on CI before the next one starts. CI runs on the `isolation` branch,
with no pull request: `ci.yml` lists the branch until the work lands, and
the last step takes it out again.

### Step 1: does runsc carry a sandbox at all

Done by hand on CI, docker and podman, rootful and rootless; the findings
are in [gVisor](#gvisor). `scripts/install-runsc.sh` installs the pinned
release step 3's tests run against.

### Step 2: the probe

`src/runtime/gvisor.rs`, modeled on `runtime/gpu.rs`: pure over `docker
info`'s `Runtimes`. `Backend::gvisor_support` answers usable, or why not and
what to run about it: no `runsc` registered, registered without
`--overlay2=none`, podman, Apple `container`. Docs: runtimes.md.

### Step 3: the `isolation` key

- `config.rs`: `isolation` on `SandboxProperties`, hashed. `"gvisor"`
  works; `"none"` and `"vm"` answer `NOT_SUPPORTED_YET`; `privileged =
  true` with it is refused in `resolve_sandbox`. A feature asking for
  `privileged` is only known at `run`, and refused there.
- `commands/run/mod.rs` `materialize`: decided next to `gpu_decision`,
  before `initializeCommand` and any build. `run_container` adds the flag to
  the argv the guards check, and every network at create.
- `worker_policy.rs` `check_run`: `--runtime runsc` passes, any other is
  refused.
- Services: `/etc/hosts` and `/etc/resolv.conf` written after `run`, on
  `start` and on `service rebuild`, where `wire_service_dns` is called.
- The throwaway containers that run the image's own shell
  (`identity_canary`, `image_passwd`) run under runsc too, and the probe
  cache key says so (`identity::context_key`).
- Tests: a `gvisor` flag for `docker_test` (docker only; skips locally
  without runsc, fails on CI), and a sandbox whose helper installs and
  bridges, whose session attaches, whose forward carries bytes, whose
  ssh-agent relay answers, which reaches a service by name, and which keeps
  a file across `stop` and `start`; `/proc/version` shows it is gVisor.
  `runsc` installed in the `test` job.
- Docs: runtimes.md, lifecycle.md, services.md, fleet.md's worker policy, a
  `decisions.md` entry for the two keys, the config-toml-spec skill.

Outside the boundary, and documented so: image builds and feature installs
run on the engine's own runtime, and so do the sandbox's services.

### Step 4: the site

The user page: installing runsc on Linux, what it protects and what it
slows, the macOS route marked untested.

### Step 5: the runtime on the instance

`Instance.runtime` in `state.rs`, written by `run`, and `Instance::backend`.
The record is a runtime and, later, where its engine is, so a sandbox whose
engine sits in its own VM fits without another pass over the call sites:
the places that splice `backend().bin()` into a `Command` get one from the
`Backend` instead (`Backend::command`), which is where an endpoint would go.
Calls acting on one instance go through it (`exec`, `start`, `stop`, `rm`,
`rebuild`, `logs`, `inspect`, `port`, `vscode`, the helper's install and
bridges, `cred_sync`, `pty`); `backend()` stays for what has no instance.
No change of behavior with one runtime.

### Step 6: the poll over every runtime in use

`RuntimeView` (`snapshot.rs`), `serve/host.rs`, `serve/events.rs`: a listing,
version, errors and event stream per runtime. A runtime that fails keeps its
last list and never delays the others. Wire change: `index.d.ts`, `api.md`.

### Step 7: services, `gc` and `update` per runtime

`commands/services.rs`: a sandbox's own services on its runtime, `global`
ones one per runtime with a note when `run` makes a second.

### Step 8: the `runtime` key

`docker | podman | apple`, the refusals at load, drift; `rebuild` across
runtimes (removed from the old one first, refused when named volumes would
be lost); capacity reports and placement list runtimes.

### Step 9: two runtimes at once on CI

A test with one instance on docker and one on podman: both listed, exec'd,
stopped and removed, and one runtime down leaves the other's instance
alone. Runs where both are installed, as on GitHub's Ubuntu runners.

### Later: the VM

Not part of steps 1-9. Once those land: `isolation = "vm"` where the runtime
gives it (Apple `container`, then Kata and krun behind a probe), then a
VirtualBox or Lima guest per sandbox, first by hand to measure the costs
above.

## Open questions

- Apple `container`: refuse `gvisor` (proposed: the user asked for a
  specific runtime), or accept its VM as at least as strong?
- `isolation = "vm"`: Kata and krun as providers of it (proposed), or
  VirtualBox and Lima only, or a value each?
- Per sandbox only, or per instance (a dispatcher's children stricter
  than the dispatcher)?
- Does an isolated sandbox also mean default-deny egress
  ([sandbawks-ideas](../explore/sandbawks-ideas.md))?
- Pass runsc's platform through, or pick it for the user?
