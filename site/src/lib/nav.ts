export const REPO_URL = 'https://github.com/Nemikolh/devsandboxes';
export const VERSION = __DEVSANDBOX_VERSION__;

export interface NavLink {
  href: string;
  label: string;
  external?: boolean;
  sub?: string;
}

export interface NavGroup {
  label: string;
  links: NavLink[];
}

export const GUIDES: NavLink[] = [
  { href: '/docs/security/github', label: 'GitHub & Git', sub: 'Security' },
  { href: '/docs/security/agent-secrets', label: 'Agent secrets', sub: 'Security' },
  { href: '/docs/security/isolation', label: 'Isolation', sub: 'Security' },
  { href: '/docs/features', label: 'Features' },
  { href: '/docs/profiles', label: 'Profiles, links & ports' },
  { href: '/docs/services-and-caches', label: 'Services & caches' },
  { href: '/docs/port-a-devcontainer', label: 'Port a devcontainer.json' },
  { href: '/docs/multiple-devices', label: 'Multiple devices' },
];

export const headerNav: NavLink[] = [
  { href: '/docs/quick-start', label: 'Docs' },
  { href: GUIDES[0].href, label: 'Guides' },
  { href: '/docs/node-api', label: 'Node API' },
  { href: REPO_URL, label: 'GitHub', external: true },
];

export function sidebarGroups(): NavGroup[] {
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
    { label: 'ADVANCED', links: GUIDES },
    {
      label: 'REFERENCE',
      links: [
        { href: '/docs/config', label: 'Configuration' },
        { href: '/docs/node-api', label: 'Node API' },
      ],
    },
    { label: 'RELEASES', links: [{ href: CHANGELOG_PAGE.href, label: 'Changelog' }] },
  ];
}

export function isGuide(path: string): boolean {
  const p = normalizePath(path);
  return GUIDES.some((g) => g.href === p);
}

export interface ReadingPage {
  href: string;
  title: string;
  description: string;
}

export const REFERENCE_PAGES: ReadingPage[] = [
  { href: '/docs/config', title: 'Configuration', description: 'Every devsandboxes.toml field, merge rule and variable.' },
  { href: '/docs/node-api', title: 'Node API', description: 'Drive devsandbox from TypeScript with the typed devsandboxes package.' },
];

export const CHANGELOG_PAGE: ReadingPage = {
  href: '/docs/changelog',
  title: 'Changelog',
  description: 'What changed in each release, newest first.',
};

export function readingOrder(docs: ReadingPage[]): ReadingPage[] {
  return [...docs, ...REFERENCE_PAGES, CHANGELOG_PAGE];
}

export function readingNeighbors(order: ReadingPage[], path: string): { prev?: ReadingPage; next?: ReadingPage } {
  const p = normalizePath(path);
  const i = order.findIndex((page) => page.href === p);
  if (i < 0) throw new Error(`reading order: ${p} is not in it (add it in nav.ts)`);
  return { prev: order[i - 1], next: order[i + 1] };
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
  if (isGuide(p)) return GUIDES[0].href;
  if (p.startsWith('/docs/')) return '/docs/quick-start';
  return undefined;
}
