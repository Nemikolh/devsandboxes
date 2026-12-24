# Platform support

What works on each platform, with docker or podman as the container
runtime.

| Feature | Linux (docker, podman) | macOS (OrbStack, Docker Desktop) | Windows (docker) |
| --- | :---: | :---: | :---: |
| Sandboxes, services, caches | ✅ | ✅ | ⚠️ untested |
| Logins kept on the host | ✅ | ✅ | ❌ use WSL2 |
| File bind mounts (`shell-rc`, Feature mounts) | ✅ | ✅ | ⚠️ untested |
| VS Code attach | ✅ | ✅ | ⚠️ untested |
| ssh-agent forwarding | ✅ | ✅ | ❌ use WSL2 |
| Port forwarding | ✅ | ✅ | ❌ use WSL2 |
| Dashboard | ✅ | ✅ | ❌ use WSL2 |

Prebuilt binaries: Linux x64 and arm64, macOS arm64 (Apple silicon), and
Windows x64. On Windows, use the Linux binary inside WSL2: the native one
has no host daemon, which the ❌ rows need.

How it works underneath: [container runtimes](../architecture/runtimes.md),
[the daemon off unix](../architecture/daemon/platform-support.md),
[ssh-agent](../architecture/helper/ssh-agent.md).
