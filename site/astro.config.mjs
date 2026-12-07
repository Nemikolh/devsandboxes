// @ts-check
// Paths resolve from this file, not the cwd, so `astro build --root site`
// works too. `astro dev` restarts on edits to the local modules imported
// here, not only this file. `/architecture` is for contributors, reached by
// URL only, so it stays out of the sitemap. Rolldown's warning that bundling
// may drop Astro's own `"use astro:head-inject"` marker (once per MDX file;
// upstream and harmless) is silenced, and only that one.
import { readFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import mdx from '@astrojs/mdx';
import { satteri } from '@astrojs/markdown-satteri';
import sitemap from '@astrojs/sitemap';
import { defineConfig } from 'astro/config';
import { packageVersion } from './src/lib/cargo.ts';
import { agentCode } from './src/lib/agent-code.ts';
import { codeChrome } from './src/lib/code-chrome.ts';
import { configDeps, configDepsStamp, watchConfigDeps } from './src/lib/config-deps.ts';
import { dropSourceTitle, headingAnchors, tableKeyWeight, tableScroll } from './src/lib/heading-anchors.ts';
import { pagefind } from './src/lib/pagefind-integration.ts';
import { devsandboxesTheme } from './src/lib/shiki-theme.ts';

const version = packageVersion(readFileSync(new URL('../Cargo.toml', import.meta.url), 'utf8'));
const localImports = configDeps(fileURLToPath(import.meta.url));
const CONTRIBUTOR_PAGES = '/architecture';
const ASTRO_HEAD_INJECT_MARKER = '"use astro:head-inject"';

export default defineConfig({
  site: 'https://devsandboxes.com',
  redirects: {
    '/docs/host-daemon': '/docs/multiple-devices',
    '/docs/machines': '/docs/multiple-devices',
    '/examples': '/docs/security/github',
    '/examples/credentials': '/docs/security/github',
    '/examples/ssh-and-git-push': '/docs/security/github',
    '/examples/parallel-agents': '/docs/quick-start',
    '/examples/services': '/docs/services-and-caches',
    '/examples/caches': '/docs/services-and-caches',
    '/examples/port-forwarding': '/docs/profiles',
    '/examples/port-a-devcontainer': '/docs/port-a-devcontainer',
    '/examples/browsers': '/docs/going-further',
  },
  integrations: [mdx(), sitemap({ filter: (page) => !new URL(page).pathname.startsWith(CONTRIBUTOR_PAGES) }), pagefind(), watchConfigDeps(localImports)],
  markdown: {
    processor: satteri({ hastPlugins: [dropSourceTitle(), headingAnchors(), tableKeyWeight(), tableScroll()] }),
    shikiConfig: {
      theme: devsandboxesTheme,
      transformers: [codeChrome(), agentCode(), configDepsStamp(localImports)],
    },
  },
  vite: {
    define: {
      __DEVSANDBOX_VERSION__: JSON.stringify(version),
    },
    build: {
      rolldownOptions: {
        onwarn(warning, warn) {
          if (warning.code === 'MODULE_LEVEL_DIRECTIVE' && warning.message.includes(ASTRO_HEAD_INJECT_MARKER)) return;
          warn(warning);
        },
      },
    },
  },
});
