<p align="center">
  <a href="https://devsandboxes.com">
    <picture>
      <source media="(prefers-color-scheme: dark)" srcset=".github/assets/logo-dark.svg">
      <img src=".github/assets/logo-light.svg" alt="devsandboxes" width="420">
    </picture>
  </a>
</p>

<h3 align="center">Give your agent access, not your secrets.</h3>

<p align="center">
  devsandboxes runs coding agents in containers on your own machine.<br>
  Their Claude, Codex, GitHub and MCP logins stay on your host.
</p>

<p align="center">
  <a href="https://devsandboxes.com/docs/quick-start"><img src="https://img.shields.io/badge/Get_started-devsandboxes.com-a9f36d?style=for-the-badge&labelColor=112014" alt="Get started at devsandboxes.com"></a>
  <a href="https://www.npmjs.com/package/devsandboxes"><img src="https://img.shields.io/npm/v/devsandboxes?style=for-the-badge&labelColor=112014&color=a9f36d" alt="npm version"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-91e6e8?style=for-the-badge&labelColor=112014" alt="MIT license"></a>
</p>

## Why

Run a coding agent on your machine and it can reach everything you can: your GitHub login, your ssh keys, every repo on your disk. So can whatever it runs: an install script, a bad dependency, a command a web page talked it into.

devsandboxes moves the agent into a container and leaves your secrets outside. The agent still uses the logins below, but the sandbox only holds placeholders, useless anywhere else. Your host adds the real credential to each call it allows:

| Login | Where you log in | What a sandbox can do with it |
| --- | --- | --- |
| **Claude Code** | `/login` in the sandbox, or on the host | Use the model and read the account |
| **Codex** | `codex login --device-auth` in the sandbox, or on the host | Use the models and read the account |
| **GitHub** (`gh`, `git push`) | On the host | Write only to the folder's own GitHub repos |
| **Sentry CLI** | On the host | Reach only the orgs you allow |
| **Hosted MCP servers** (Linear, Notion and [others](https://devsandboxes.com/docs/security/agent-secrets#mcp-servers)) | From your agent, or on the host | Use the server |

A login made in a sandbox is stored only after you confirm it on the host. The first four each need their [Feature](https://devsandboxes.com/docs/features) in the config; MCP servers need nothing.

A GitHub token scoped to one repo helps too, but the agent can still read it and leak it, and you need one per project. Here one GitHub login serves every sandbox, and each sandbox writes only to its own repos.

## Quick start

You need `git`, `curl` and docker or podman, on Linux or an Apple silicon Mac ([platform support](docs/reference/platform-support.md)).

### With your agent

Paste this into Claude Code, Codex or any agent with a shell, from your repo:

```text
Set up devsandboxes for the repo you are in, so that I can run my coding agent in a sandbox that never holds my secrets.

1. Check that docker or podman is running, then install the CLI with `npm i -g devsandboxes`.
2. Read the two skills in https://github.com/Nemikolh/devsandboxes/tree/main/skills and follow them over your own assumptions.
3. If I have no devsandboxes.toml yet, create one in a `sandboxes` folder next to the repo. Add a sandbox for this repo, with the image, Features and setup command it needs. If the repo has a devcontainer.json, port that instead.
4. Add the Feature `ghcr.io/devsandboxes/features/gh:1`, and `ghcr.io/devsandboxes/features/claude-code:1` or `ghcr.io/devsandboxes/features/codex:1` for the agent I use. Put no token, and no env var or mount for a login, in the config.
5. Run `devsandbox ls` in that folder and fix every error it reports.
6. Ask me to run `devsandbox login github --feature ghcr.io/devsandboxes/features/gh:1` myself in another terminal, and wait until I have. Never ask me to give you a token.
7. Start the sandbox with `devsandbox run`, run the repo's tests in it with `devsandbox exec`, and report what happened.
8. Tell me how to start my agent in the sandbox, log it in, and confirm that login from the dashboard.

Ask me before anything destructive.
```

### By hand

```bash
npm i -g devsandboxes
```

Create a folder next to your repo, with one `devsandboxes.toml`:

```toml
[sandbox.web]
folder = "../web"   # your repo
image = "mcr.microsoft.com/devcontainers/base:ubuntu"

[sandbox.web.features]
"ghcr.io/devsandboxes/features/gh:1" = {}
"ghcr.io/devsandboxes/features/claude-code:1" = {}
```

Then, from that folder (`../web` must already have its GitHub remote):

```bash
devsandbox login github --feature ghcr.io/devsandboxes/features/gh:1
devsandbox run web
devsandbox exec web claude
```

1. `login` shows what the `gh` Feature may do and asks you to approve it, then opens GitHub to create a fine-grained token. Select your repo there and paste the token back.
2. In a second terminal, run `devsandbox`, from the same folder. This is the dashboard.
3. In Claude Code, run `/login`, pick your Claude subscription, then confirm the login in the dashboard.

The [quick start guide](https://devsandboxes.com/docs/quick-start) has the other ways to install.

## How GitHub access is limited

- **The allowed repos are the folder's GitHub remotes**, `origin` and an `upstream` alike, read once before its first run. A remote added later doesn't count until you list it in the config.
- **Tags, releases and branch deletions wait for your approval.** Other pushes don't, force-pushes included: protect `main` on GitHub, or [ask for every push](https://devsandboxes.com/docs/security/github#the-repo-fence).

## What you also get

- **Devcontainer images and Features.** [Port a `devcontainer.json`](https://devsandboxes.com/docs/port-a-devcontainer) and keep what you already use.
- **Databases and caches.** Declare [services](https://devsandboxes.com/docs/services-and-caches) once, shared or one per sandbox.

## What it doesn't protect

- **The network is open.** An agent can send out anything it can read: your code, and any `.env` in the repo.
- **Your checkout is writable.** A sandbox edits your real files by default, so review its changes before you build or run them on the host. [`checkout = "clone"`](https://devsandboxes.com/docs/config#project-and-worktrees) gives it a clone instead.
- **Access can still be misused.** An agent can't take your Linear login, but it can use Linear.
- **Without the `gh` Feature, your ssh-agent isn't limited.** The sandbox can use every key in it.
- **Other secrets aren't covered:** API keys, other agents' logins, MCP servers off the list, and anything you mount or put in an env var.
- **Containers share the host's kernel**, unless your runtime puts them in a VM.

The details are in [GitHub & Git](https://devsandboxes.com/docs/security/github) and [Agent secrets](https://devsandboxes.com/docs/security/agent-secrets).

## Documentation

[Guides](https://devsandboxes.com/docs/quick-start) · [Configuration](https://devsandboxes.com/docs/config) · [Node API](https://devsandboxes.com/docs/node-api) · [Platform support](docs/reference/platform-support.md) · [Changelog](CHANGELOG.md) · [How it works](docs/README.md) · [Known limitations](docs/status.md#known-limitations)

Found a bug, or stuck on setup? [Open an issue](https://github.com/Nemikolh/devsandboxes/issues).

## License

[MIT](LICENSE)
