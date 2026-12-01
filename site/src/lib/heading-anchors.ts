// Sätteri hast plugins for the Markdown pipeline. Astro's own heading-ids
// plugin runs after these and keeps an existing `id`, so `headingAnchors`
// assigns ids with the same slugger and text Astro uses and `getHeadings()`
// agrees with the anchors. Every depth is slugged so the dedupe sequence
// (`-1`, `-2`) matches Astro's, and `dropSourceTitle` (the H1 of repo files
// rendered as pages, `SKILL.md` and `CHANGELOG.md`, whose layout owns the
// real title) runs before it. Only the TOC's two depths get a visible `#`
// permalink, an empty anchor (the `#` is CSS) so it stays out of the heading
// text Astro collects. `tableKeyWeight` weights a table row's first cell, the
// key a reference table defines, up for Pagefind, so a search for it lands
// on its row; `tableScroll` wraps tables so wide ones scroll on their own on
// mobile while staying real full-width tables.
import type { SatteriProcessorOptions } from '@astrojs/markdown-satteri';
import GithubSlugger from 'github-slugger';

type HastPluginEntry = NonNullable<SatteriProcessorOptions['hastPlugins']>[number];

const TOC_DEPTHS = new Set(['h2', 'h3']);

export const slugSource = (headingText: string): string => headingText.trim().replace(/^[^\p{L}\p{N}]+/u, '');

export function headingAnchors(): HastPluginEntry {
  return () => {
    const slugger = new GithubSlugger();
    return {
      name: 'devsandboxes:heading-anchors',
      element: {
        filter: ['h1', 'h2', 'h3', 'h4', 'h5', 'h6'],
        visit(node, ctx) {
          const text = ctx.textContent(node).trim();
          const existing = node.properties?.id;
          const slug = typeof existing === 'string' ? existing : slugger.slug(slugSource(text));
          if (typeof existing !== 'string') ctx.setProperty(node, 'id', slug);
          if (!TOC_DEPTHS.has(node.tagName)) return;
          ctx.prependChild(node, {
            type: 'element',
            tagName: 'a',
            properties: {
              href: `#${slug}`,
              className: ['heading-anchor'],
              ariaLabel: `Link to section: ${text}`,
            },
            children: [],
          });
        },
      },
    };
  };
}

export function dropSourceTitle(): HastPluginEntry {
  return ({ fileURL }) => {
    const path = fileURL?.pathname ?? '';
    if (!path.endsWith('/SKILL.md') && !path.endsWith('/CHANGELOG.md')) return null;
    return {
      name: 'devsandboxes:drop-source-title',
      element: {
        filter: ['h1'],
        visit(node, ctx) {
          ctx.removeNode(node);
        },
      },
    };
  };
}

export function tableKeyWeight(): HastPluginEntry {
  return {
    name: 'devsandboxes:table-key-weight',
    element: {
      filter: ['td'],
      visit(node, ctx) {
        const row = ctx.parent(node);
        const i = ctx.indexOf(node);
        if (!row || i === undefined) return;
        if (row.children.slice(0, i).some((c) => c.type === 'element')) return;
        ctx.setProperty(node, 'dataPagefindWeight', '3');
      },
    },
  };
}

export function tableScroll(): HastPluginEntry {
  return {
    name: 'devsandboxes:table-scroll',
    element: {
      filter: ['table'],
      visit(node, ctx) {
        ctx.wrapNode(node, {
          type: 'element',
          tagName: 'div',
          properties: { className: ['table-scroll'], tabIndex: 0, role: 'region', ariaLabel: 'Table' },
          children: [],
        });
      },
    },
  };
}
