// The site's content collections and their frontmatter. `order` is reading
// order, lower first. `spec` is the config agent skill rendered as-is at
// `/docs/config`: the skill is the spec, so the site keeps no second copy.
// An example's `description` is its card text, lead and meta description,
// its `order` also the `EXAMPLE 0N` number, and an unknown `related` slug
// fails the build. `architecture` is for contributors: outside the docs'
// sidebar, reading order, search index and sitemap.
import { defineCollection } from 'astro:content';
import { glob } from 'astro/loaders';
import { z } from 'astro/zod';
import { EXAMPLE_ICONS } from './lib/examples';

const docs = defineCollection({
  loader: glob({ base: './src/content/docs', pattern: '**/*.{md,mdx}' }),
  schema: z.object({
    title: z.string(),
    description: z.string(),
    eyebrow: z.string(),
    order: z.number(),
  }),
});

const spec = defineCollection({
  loader: glob({ base: '../skills/config-toml-spec', pattern: 'SKILL.md' }),
  schema: z.object({
    name: z.string(),
    description: z.string(),
  }),
});

const examples = defineCollection({
  loader: glob({ base: './src/content/examples', pattern: '*.mdx' }),
  schema: z.object({
    title: z.string(),
    description: z.string(),
    order: z.number(),
    icon: z.enum(EXAMPLE_ICONS),
    tags: z.array(z.string()).min(1),
    related: z.array(z.string()).optional(),
  }),
});

const architecture = defineCollection({
  loader: glob({ base: './src/content/architecture', pattern: '*.mdx' }),
  schema: z.object({
    title: z.string(),
    description: z.string(),
    eyebrow: z.string(),
    order: z.number(),
  }),
});

export const collections = { docs, spec, examples, architecture };
