# A VM per sandbox

Status: one VM per sandbox is agreed, how is proposed; nothing built. The
`runtime` and `isolation` keys, gVisor and instances on several runtimes
exist: [decisions](../../architecture/decisions.md#isolation-is-a-requirement),
[runtimes](../../architecture/runtimes.md#pinning). No container at all is
built too; what it could still do is in
[host-sandboxes](../explore/host-sandboxes.md).

A container on docker or podman shares a kernel with every other container
of that engine, and gVisor puts a userspace one in between. A VM is the
strongest boundary and the slowest: a guest kernel per sandbox, on the CPU's
virtualization, at the price of a boot, memory and disk each. It is always
one sandbox's own, never shared by two, so it keeps the sandbox from the
host and from every other sandbox.

A provider (VirtualBox, Lima) belongs to the host that has it, not to a
config shared with people on other hosts. As with gVisor, a host that can't
give a VM refuses the `run`, never falls back.

## The shape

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
  work as on any docker. The record then says where the engine is, next to
  which runtime (`Instance::runtime`), and `Backend::command` is where that
  endpoint goes.
- **Files**: the guest is given the instance's binds and nothing else (its
  worktree, the companion `.git`, its caches), so the host's editor sees
  the files live. `checkout = "clone"` keeps your `.git` out of it.
- **Services**: a sandbox's own run in its VM, beside it. A `global` one is
  outside every VM: refused at first.
- **Cost to measure**: boot time, memory held per sandbox, images pulled
  once per guest unless the base has them, shared-folder speed on big
  trees.

## Rollout

1. `isolation = "vm"` where the runtime gives it: Apple `container`, then
   Kata and krun behind a probe, as gVisor's.
2. A VirtualBox or Lima guest per sandbox, first by hand to measure the
   costs above.

## Open questions

- Kata and krun as providers of `vm` (proposed), or VirtualBox and Lima
  only, or a value each?
- A guest that runs macOS instead of Linux, for Xcode behind a real
  boundary? Lima has them as experimental since 2.1, on Apple silicon only.
  A Linux host has no such need: its guests already run what it runs.
- Per sandbox only, or per instance (a dispatcher's children stricter
  than the dispatcher)?
- Does an isolated sandbox also mean default-deny egress
  ([sandbawks-ideas](../explore/sandbawks-ideas.md))?
- gVisor: pass runsc's platform through (systrap by default, KVM better on
  bare metal), or pick it for the user?
