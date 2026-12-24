// Every page's agent prompt, by id (`<AgentPrompt prompt="…" />`). Kept here,
// not in the MDX, so a test can check them all. No `<placeholders>` but
// `<agent>` (filled on copy): the agent works out the specifics itself.
// Every prompt is framed by the same shared items (read the skills, work out
// the specifics, validate, ask before destructive actions), so all prompts
// stay consistent.

export const SKILLS_URL = 'https://github.com/Nemikolh/devsandboxes/tree/main/skills';

export interface AgentPromptSpec {
  summary: string;
  goal: string;
  steps: string[];
  verify: string[];
}

export function buildAgentPrompt({ goal, steps, verify }: AgentPromptSpec): string {
  const items = [
    `Read the devsandbox-cli and config-toml-spec skills first (load them if they are installed, otherwise read them from ${SKILLS_URL}). Follow them over your own assumptions: unknown config keys are hard errors.`,
    "Work out the specifics yourself: the repo is the one you are running in; my devsandbox config dir is the folder holding devsandboxes.toml (devsandbox runs in it, or takes it with `-C`), usually the one whose sandboxes' `folder` points at this repo; `devsandbox ls` there lists its sandboxes, `devsandbox ps -a` the instances that exist and `devsandbox service ls` the services. Pick names that fit the ones already there. Ask me only for what you cannot determine.",
    ...steps,
    'Validate with `devsandbox ls` in the config dir and fix every error it reports before going on.',
    ...verify,
    'Ask me before anything destructive: devsandbox rm, gc, rebuild --force, service rebuild, deleting files or branches.',
  ];
  return [goal, '', ...items.map((s, i) => `${i + 1}. ${s}`)].join('\n');
}

export const AGENT_PROMPTS = {
  'quick-start': {
    summary: 'A sandbox for your repo and your agent, your logins kept on the host.',
    goal: 'Set up devsandbox for the repo you are in, so that I can run my coding agent in a sandbox that never holds my secrets.',
    steps: [
      'Check that docker or podman is running, then install the CLI with `npm i -g devsandboxes` if `devsandbox` is not installed yet.',
      'If I have no config dir yet, create one outside the repo (a sibling folder named `sandboxes` is fine) holding a `devsandboxes.toml`; a sandbox\'s `folder` is its repo\'s path relative to that dir.',
      'Look at the repo to pick the base image, devcontainer Features and `postCreateCommand` it needs. If it has a `.devcontainer/devcontainer.json`, port that instead.',
      'If the repo needs a database, add it as a `[services.*]` entry, listed in the sandbox\'s `services`.',
      'Add the Feature `ghcr.io/devsandboxes/features/gh:1`, and `ghcr.io/devsandboxes/features/claude-code:1` or `ghcr.io/devsandboxes/features/codex:1` for the agent I use. Put no token, and no env var or mount for a login, in the config.',
    ],
    verify: [
      'Ask me to run `devsandbox login github --feature ghcr.io/devsandboxes/features/gh:1` myself in another terminal, and wait until I have. Never ask me to give you a token.',
      "Start an instance with `devsandbox run`, run the repo's tests in it with `devsandbox exec`, and report what happened.",
      'Tell me how to start my agent in the sandbox, log it in (`/login` in Claude Code, `codex login --device-auth` for Codex), and confirm that login from the dashboard, which `devsandbox` opens.',
    ],
  },
  'services-and-caches': {
    summary: 'A shared Postgres, a private Redis per instance, and package caches.',
    goal: 'Give my devsandbox sandboxes the services the repo you are in needs, and package caches so rebuilds stop re-downloading dependencies.',
    steps: [
      'Add each service the repo uses as a `[services.*]` entry, listed in `services` of a template every sandbox `extends`: `scope = "global"` for one shared dev database, no `scope` for one per instance. Point the env vars the repo reads at the service names as hosts with `containerEnv`.',
      'Find which package managers the sandboxes use and add them to `caches` in that template. Keep each cache per instance (a bare name). Ask me before adding `scope = "global"`: a shared cache lets any sandbox using it put code in the others.',
    ],
    verify: [
      'Existing instances now drift: list them with `devsandbox ps -a` and ask me before running `devsandbox rebuild` on each. Then start an instance with `devsandbox run` and check `devsandbox service ls`.',
    ],
  },
  'port-a-devcontainer': {
    summary: 'Your devcontainer.json, ported to a sandbox.',
    goal: "Port the devcontainer.json of the repo you are in to a sandbox in my devsandboxes.toml.",
    steps: [
      "Read the repo's `.devcontainer/devcontainer.json` and any Dockerfile or docker-compose.yml it references; do not modify them.",
      'Add a sandbox whose `folder` points at the repo and copy the implemented properties over; rebase `build` paths onto the config dir.',
      'Replace the Feature `ghcr.io/devcontainers/features/github-cli` with `ghcr.io/devsandboxes/features/gh:1` if it is there, and carry over no token, login mount or login env var: list them for me instead.',
      'Drop the properties the config-toml-spec lists as ignored and tell me what each did; turn compose services into `[services.*]` listed in `services`.',
    ],
    verify: ['Start an instance with `devsandbox run` and report any `warning:` lines.'],
  },
  github: {
    summary: 'gh and git push in a sandbox, the token kept on the host.',
    goal: 'Give the devsandbox sandbox of the repo you are in gh and git push, with the GitHub token kept on my host.',
    steps: [
      'Add the feature `ghcr.io/devsandboxes/features/gh:1` to that sandbox, replacing `ghcr.io/devcontainers/features/github-cli` if it has it. Add no token, env var or mount for it. If the repo works across other repos of mine, ask me which before listing them in `access.github.repos`.',
      "Do not run `devsandbox login` yourself: ask me to run `devsandbox login github --feature ghcr.io/devsandboxes/features/gh:1` on the host (with `github@` followed by the profile's name, like `github@work`, instead of `github` when the sandbox's instances run in a profile, to log in that profile's own account), and wait until I have.",
    ],
    verify: [
      'Start an instance with `devsandbox run`; if it asks to approve a claim, let me answer. Check `gh pr list` works in it through `devsandbox exec`. Push only when I ask.',
    ],
  },
  'agent-secrets': {
    summary: 'Claude Code in a sandbox, its login kept on the host.',
    goal: 'Run Claude Code in the devsandbox sandbox of the repo you are in, with its login kept on my host.',
    steps: [
      'Add the feature `ghcr.io/devsandboxes/features/claude-code:1` to that sandbox. Remove any mount of a host `~/.claude`, any Claude Code install in its lifecycle commands, and any `BROWSER` it sets in `containerEnv`.',
      'Do not log in yourself: tell me to either run `claude setup-token` then `devsandbox login anthropic` on the host, or run `/login` in Claude Code in the instance and confirm it on the host, and wait until I have.',
    ],
    verify: [
      'Existing instances now drift: list them with `devsandbox ps -a` and ask me before running `devsandbox rebuild` on each. Then start an instance with `devsandbox run` and check `claude -p "say hi"` answers in it through `devsandbox exec`.',
    ],
  },
} satisfies Record<string, AgentPromptSpec>;

export type AgentPromptId = keyof typeof AGENT_PROMPTS;
