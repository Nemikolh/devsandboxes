export const REPO_URL = 'https://github.com/Nemikolh/devsandboxes';
export const VERSION = __DEVSANDBOX_VERSION__;

export interface NavLink {
  href: string;
  label: string;
  external?: boolean;
}

export interface NavGroup {
  label: string;
  links: NavLink[];
}

export const headerNav: NavLink[] = [
  { href: '/docs/quick-start', label: 'Docs' },
  { href: '/examples', label: 'Examples' },
  { href: '/docs/node-api', label: 'Node API' },
  { href: REPO_URL, label: 'GitHub', external: true },
];

export function sidebarGroups(examples: NavLink[]): NavGroup[] {
  return [
    {
      label: 'GETTING STARTED',
      links: [
        { href: '/docs/quick-start', label: 'Quick start' },
        { href: '/docs/vs-docker', label: 'Compared to docker' },
        { href: '/docs/going-further', label: 'Going further' },
      ],
    },
    { label: 'DASHBOARD', links: [{ href: '/docs/dashboard', label: 'Dashboard tour' }] },
    {
      label: 'REFERENCE',
      links: [
        { href: '/docs/machines', label: 'Machines' },
        { href: '/docs/config', label: 'Configuration' },
        { href: '/docs/node-api', label: 'Node API' },
      ],
    },
    { label: 'EXAMPLES', links: [{ href: '/examples', label: 'All examples' }, ...examples] },
    { label: 'RELEASES', links: [{ href: CHANGELOG_PAGE.href, label: 'Changelog' }] },
  ];
}

export interface ReadingPage {
  href: string;
  title: string;
  description: string;
  kind: 'docs' | 'examples-index' | 'example';
}

export const REFERENCE_PAGES: ReadingPage[] = [
  { href: '/docs/config', title: 'Configuration', description: 'Every devsandboxes.toml field, merge rule and variable.', kind: 'docs' },
  { href: '/docs/node-api', title: 'Node API', description: 'Drive devsandbox from TypeScript with the typed devsandboxes package.', kind: 'docs' },
];

export const CHANGELOG_PAGE: ReadingPage = {
  href: '/docs/changelog',
  title: 'Changelog',
  description: 'What changed in each release, newest first.',
  kind: 'docs',
};

export const EXAMPLES_INDEX: ReadingPage = {
  href: '/examples',
  title: 'Examples',
  description: 'Complete configs for real setups: parallel agents, shared services, caches and more.',
  kind: 'examples-index',
};

export function readingOrder(docs: ReadingPage[], examples: ReadingPage[]): ReadingPage[] {
  return [...docs, ...REFERENCE_PAGES, EXAMPLES_INDEX, ...examples, CHANGELOG_PAGE];
}

export function readingNeighbors(order: ReadingPage[], path: string): { prev?: ReadingPage; next?: ReadingPage } {
  const p = normalizePath(path);
  const i = order.findIndex((page) => page.href === p);
  if (i < 0) throw new Error(`reading order: ${p} is not in it (add it in nav.ts)`);
  return { prev: order[i - 1], next: order[i + 1] };
}

export function pagerKicker(page: ReadingPage, dir: 'prev' | 'next'): string {
  if (page.kind === 'example') return dir === 'prev' ? 'PREVIOUS EXAMPLE' : 'NEXT EXAMPLE';
  if (page.kind === 'examples-index' && dir === 'prev') return 'ALL EXAMPLES';
  return dir === 'prev' ? 'PREVIOUS' : 'UP NEXT';
}

export function sourceUrl(path: string, action: 'edit' | 'view'): string {
  return `${REPO_URL}/${action === 'edit' ? 'edit' : 'blob'}/main/${path}`;
}

export function normalizePath(path: string): string {
  return path.length > 1 ? path.replace(/\/+$/, '') : path;
}

export function activeHeaderHref(path: string): string | undefined {
  const p = normalizePath(path);
  if (p === '/docs/node-api') return '/docs/node-api';
  if (p === '/examples' || p.startsWith('/examples/')) return '/examples';
  if (p.startsWith('/docs/')) return '/docs/quick-start';
  return undefined;
}
