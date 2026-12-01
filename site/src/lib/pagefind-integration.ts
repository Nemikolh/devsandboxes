// Pagefind over the built site: a plain `astro:build:done` hook calling the
// Node API (not `astro-pagefind`, which also pulls in Pagefind's stock UI the
// site doesn't use). `pnpm dev` has no built HTML to index, so it serves the
// index from the last `pnpm build` under `/pagefind/`; without one the search
// dialog says so instead of failing. `EXCLUDE_SELECTORS` lists the chrome that
// sits inside indexed regions but isn't content (code-block headers, the agent
// prompt's copy card, heading permalinks, the title period), one list instead
// of `data-pagefind-ignore` on every component that renders them.
// `writeFiles` always emits the stock UI bundles (`STOCK_UI`); the site
// searches through `pagefind.js` from its own dialog, so they are deleted.
import { existsSync, readdirSync, readFileSync, rmSync } from 'node:fs';
import { extname, join, normalize, sep } from 'node:path';
import { fileURLToPath } from 'node:url';
import type { AstroIntegration } from 'astro';
import { close, createIndex } from 'pagefind';

export const EXCLUDE_SELECTORS = ['.code-head', '.agent-prompt', '.heading-anchor', '.title-period'];

export const STOCK_UI = /^pagefind-(?:ui|component-ui|modular-ui)\.(?:js|css)$|^pagefind-highlight\.js$/;

const MIME: Record<string, string> = {
  '.js': 'text/javascript',
  '.json': 'application/json',
  '.css': 'text/css',
  '.wasm': 'application/wasm',
};

export function pagefind(): AstroIntegration {
  let outDir: string | undefined;
  return {
    name: 'devsandboxes:pagefind',
    hooks: {
      'astro:config:done': ({ config }) => {
        outDir = fileURLToPath(config.outDir);
      },
      'astro:server:setup': ({ server }) => {
        server.middlewares.use((req, res, next) => {
          const path = req.url?.split('?')[0] ?? '';
          if (!outDir || !path.startsWith('/pagefind/')) return next();
          const root = join(outDir, 'pagefind');
          const file = normalize(join(outDir, decodeURIComponent(path)));
          if (!file.startsWith(root + sep) || !existsSync(file)) {
            res.statusCode = 404;
            res.end('No search index: run `pnpm build` once.');
            return;
          }
          res.setHeader('Content-Type', MIME[extname(file)] ?? 'application/octet-stream');
          res.end(readFileSync(file));
        });
      },
      'astro:build:done': async ({ dir, logger }) => {
        const site = fileURLToPath(dir);
        const { index, errors } = await createIndex({ excludeSelectors: EXCLUDE_SELECTORS });
        if (!index) throw new Error(`pagefind: ${errors.join('; ')}`);
        const added = await index.addDirectory({ path: site });
        if (added.errors.length) throw new Error(`pagefind: ${added.errors.join('; ')}`);
        const written = await index.writeFiles({ outputPath: join(site, 'pagefind') });
        if (written.errors.length) throw new Error(`pagefind: ${written.errors.join('; ')}`);
        await close();
        const bundle = join(site, 'pagefind');
        for (const f of readdirSync(bundle)) if (STOCK_UI.test(f)) rmSync(join(bundle, f));
        logger.info(`indexed ${added.page_count} pages`);
      },
    },
  };
}
