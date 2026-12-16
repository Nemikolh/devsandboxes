// Shiki transformer wrapping every highlighted block in the `.code-block`
// chrome: a header label (the fence's `title="…"` verbatim, else the
// language, shells as TERMINAL) and a copy button. A transformer, not a
// rehype plugin, so it applies uniformly to `.md`, `.mdx` (Astro's Sätteri
// pipeline has no rehype) and direct `codeToHtml` calls, where `title`
// overrides the fence meta; Sätteri passes the raw fence string as `meta`,
// Shiki a `{ __raw }`. The Lucide icons are inline because this runs inside
// Shiki, not Astro. A `collapsed` fence longer than `COLLAPSED_LINES` gets a
// show-all toggle; its markup is the collapsed state, but CSS only clips while
// `<html data-js>` (set before first paint), so without JS the block reads in
// full and the toggle is hidden. The CSS clips the `pre` rather than hiding
// lines, so copy (`pre.innerText`) still gets every line.
import type { Element, ElementContent } from 'hast';
import type { ShikiTransformer } from 'shiki';

const TERMINAL_LANGS = new Set(['bash', 'sh', 'shell', 'zsh', 'console', 'shellscript']);

export function metaAttr(meta: string | undefined, key: string): string | undefined {
  const m = meta?.match(new RegExp(`(?:^|\\s)${key}=(?:"([^"]*)"|'([^']*)')`));
  return m ? (m[1] ?? m[2]) : undefined;
}

export function metaFlag(meta: string | undefined, key: string): boolean {
  if (!meta) return false;
  return meta
    .replace(/"[^"]*"|'[^']*'/g, '""')
    .split(/\s+/)
    .includes(key);
}

export const COLLAPSED_LINES = 10;

export function expandLabel(lines: number): string {
  return `Show all ${lines} lines`;
}

export const COLLAPSE_LABEL = 'Show less';

export function countLines(pre: Element): number {
  const code = pre.children.find((n): n is Element => n.type === 'element' && n.tagName === 'code');
  if (!code) return 0;
  return code.children.filter((n) => n.type === 'element' && String(n.properties.class).split(' ').includes('line'))
    .length;
}

export function codeId(text: string): string {
  let h = 5381;
  for (let i = 0; i < text.length; i++) h = ((h * 33) ^ text.charCodeAt(i)) >>> 0;
  return `code-${h.toString(36)}`;
}

export function parseTitle(meta: string | undefined): string | undefined {
  return metaAttr(meta, 'title');
}

export function codeLabel(lang: string | undefined, meta: string | undefined): string {
  const title = parseTitle(meta);
  if (title) return title;
  const l = (lang ?? '').toLowerCase();
  if (!l || l === 'plaintext' || l === 'text' || l === 'txt') return 'CODE';
  return TERMINAL_LANGS.has(l) ? 'TERMINAL' : l.toUpperCase();
}

export function rawMeta(meta: unknown): string | undefined {
  if (typeof meta === 'string') return meta;
  if (meta && typeof meta === 'object' && '__raw' in meta) {
    const raw = (meta as { __raw?: unknown }).__raw;
    return typeof raw === 'string' ? raw : undefined;
  }
  return undefined;
}

type IconNode = [string, Record<string, string>][];

const COPY_ICON: IconNode = [
  ['rect', { width: '14', height: '14', x: '8', y: '8', rx: '2', ry: '2' }],
  ['path', { d: 'M4 16c-1.1 0-2-.9-2-2V4c0-1.1.9-2 2-2h10c1.1 0 2 .9 2 2' }],
];
const CHECK_ICON: IconNode = [['path', { d: 'M20 6 9 17l-5-5' }]];
const isSerializedStringMetaKey = (key: string): boolean => /^\d+$/.test(key);
const CHEVRON_ICON: IconNode = [['path', { d: 'm6 9 6 6 6-6' }]];

function el(tagName: string, properties: Element['properties'], children: ElementContent[] = []): Element {
  return { type: 'element', tagName, properties, children };
}

function icon(node: IconNode, className: string): Element {
  return el(
    'svg',
    {
      xmlns: 'http://www.w3.org/2000/svg',
      width: '14',
      height: '14',
      viewBox: '0 0 24 24',
      fill: 'none',
      stroke: 'currentColor',
      strokeWidth: '2',
      strokeLinecap: 'round',
      strokeLinejoin: 'round',
      ariaHidden: 'true',
      className: [className],
    },
    node.map(([tag, attrs]) => el(tag, attrs)),
  );
}

function collapseFoot(id: string, lines: number): Element {
  return el('div', { className: ['code-foot'] }, [
    el(
      'button',
      {
        type: 'button',
        className: ['collapse-button'],
        dataCollapseToggle: '',
        ariaExpanded: 'false',
        ariaControls: [id],
      },
      [
        icon(CHEVRON_ICON, 'icon-chevron'),
        el('span', { className: ['collapse-text'] }, [{ type: 'text', value: expandLabel(lines) }]),
      ],
    ),
  ]);
}

export function codeChromeWrap(
  pre: Element,
  label: string,
  lang: string | undefined,
  collapse?: { id: string; lines: number },
): Element {
  if (collapse) pre.properties.id = collapse.id;
  const props: Element['properties'] = { className: ['code-block'], dataLang: lang ?? '' };
  if (collapse) Object.assign(props, { dataCollapsed: '', dataLines: String(collapse.lines) });
  return el('div', props, [
    el('div', { className: ['code-head'] }, [
      el('span', {}, [el('span', { className: ['code-dot'], ariaHidden: 'true' }), { type: 'text', value: label }]),
      el(
        'button',
        {
          type: 'button',
          className: ['copy-button'],
          dataCopy: '',
          ariaLabel: `Copy ${label.toLowerCase()} code`,
        },
        [
          icon(COPY_ICON, 'icon-copy'),
          icon(CHECK_ICON, 'icon-check'),
          el('span', { className: ['copy-text'], ariaLive: 'polite' }, [{ type: 'text', value: 'Copy' }]),
        ],
      ),
    ]),
    pre,
    ...(collapse ? [collapseFoot(collapse.id, collapse.lines)] : []),
  ]);
}

export function codeChrome(opts: { title?: string } = {}): ShikiTransformer {
  return {
    name: 'devsandboxes:code-chrome',
    pre(pre) {
      for (const k of Object.keys(pre.properties)) if (isSerializedStringMetaKey(k)) delete pre.properties[k];
      pre.properties.tabindex = '0';
    },
    root(root) {
      const pre = root.children.find((n): n is Element => n.type === 'element' && n.tagName === 'pre');
      if (!pre) return;
      const lang = this.options.lang;
      const meta = rawMeta(this.options.meta);
      const label = opts.title ?? codeLabel(lang, meta);
      const lines = countLines(pre);
      const collapse =
        metaFlag(meta, 'collapsed') && lines > COLLAPSED_LINES
          ? { id: codeId(`${meta}\n${this.source}`), lines }
          : undefined;
      root.children = [codeChromeWrap(pre, label, lang, collapse)];
    },
  };
}
