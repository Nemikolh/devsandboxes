// Pure helpers behind the examples collection: ordering, prev/next, related
// lookups and the agent prompt. No `astro:content` import, so vitest can load it.
// The frontmatter schema accepts only `EXAMPLE_ICONS`, and `ExampleIcon.astro`
// maps each through a `Record<ExampleIconName, …>`, so a new icon name fails
// `astro check` until mapped. Every agent prompt is framed by the same shared
// items (read the skills, work out the specifics, validate, ask before
// destructive actions), so all prompts stay consistent.

export const EXAMPLE_ICONS = [
  'git-branch',
  'database',
  'hard-drive',
  'key-round',
  'plug',
  'file-code',
  'globe-lock',
] as const;

export type ExampleIconName = (typeof EXAMPLE_ICONS)[number];

export interface ExampleMeta {
  id: string;
  data: {
    title: string;
    description: string;
    order: number;
    icon: ExampleIconName;
    tags: string[];
    related?: string[];
  };
}

export function sortExamples<T extends ExampleMeta>(examples: T[]): T[] {
  return [...examples].sort((a, b) => a.data.order - b.data.order || a.id.localeCompare(b.id));
}

export function exampleNumber(index: number): string {
  return String(index + 1).padStart(2, '0');
}

export function resolveRelated<T extends ExampleMeta>(entry: T, all: T[]): T[] {
  return (entry.data.related ?? []).map((slug) => {
    const found = all.find((e) => e.id === slug);
    if (!found) throw new Error(`example \`${entry.id}\`: related slug \`${slug}\` is not an example`);
    if (found === entry) throw new Error(`example \`${entry.id}\` lists itself as related`);
    return found;
  });
}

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
