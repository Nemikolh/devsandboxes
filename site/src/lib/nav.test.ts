import { describe, expect, it } from 'vitest';
import {
  activeHeaderHref,
  CHANGELOG_PAGE,
  GUIDES,
  isGuide,
  readingNeighbors,
  readingOrder,
  type ReadingPage,
  sidebarGroups,
  sourceUrl,
} from './nav';

const page = (href: string): ReadingPage => ({ href, title: href, description: '' });
const quickStart = page('/docs/quick-start');
const features = page('/docs/features');
const order = readingOrder([quickStart, features]);

describe('readingOrder', () => {
  it('runs docs and guides, references, then the changelog', () => {
    expect(order.map((p) => p.href)).toEqual(['/docs/quick-start', '/docs/features', '/docs/config', '/docs/node-api', '/docs/changelog']);
  });
});

describe('sidebarGroups', () => {
  it('puts the dashboard tour, then the guides, after getting started', () => {
    const groups = sidebarGroups();
    expect(groups.map((g) => g.label)).toEqual(['GETTING STARTED', 'DASHBOARD', 'ADVANCED', 'REFERENCE', 'RELEASES']);
    expect(groups[1].links.map((l) => l.href)).toEqual(['/docs/dashboard']);
    expect(groups[2].links).toBe(GUIDES);
  });

  it('opens the guides with the security pages, under one sub-heading', () => {
    expect(GUIDES.slice(0, 3).map((l) => [l.href, l.sub])).toEqual([
      ['/docs/security/github', 'Security'],
      ['/docs/security/agent-secrets', 'Security'],
      ['/docs/security/isolation', 'Security'],
    ]);
    expect(GUIDES.slice(3).every((l) => l.sub === undefined)).toBe(true);
  });

  it('ends with the changelog', () => {
    expect(sidebarGroups().at(-1)?.links).toEqual([{ href: CHANGELOG_PAGE.href, label: 'Changelog' }]);
  });
});

describe('activeHeaderHref', () => {
  it('keeps Docs current on every hand-written docs page but the guides', () => {
    expect(activeHeaderHref('/docs/dashboard')).toBe('/docs/quick-start');
    expect(activeHeaderHref('/docs/dashboard/')).toBe('/docs/quick-start');
    expect(activeHeaderHref('/docs/node-api')).toBe('/docs/node-api');
  });

  it('makes Guides current on every guide', () => {
    expect(activeHeaderHref('/docs/features/')).toBe('/docs/security/github');
    expect(activeHeaderHref('/docs/multiple-devices')).toBe('/docs/security/github');
  });
});

describe('isGuide', () => {
  it('matches the guides only, with or without the slash', () => {
    expect(isGuide('/docs/security/agent-secrets/')).toBe(true);
    expect(isGuide('/docs/quick-start')).toBe(false);
  });
});

describe('readingNeighbors', () => {
  it('has no prev at the start and no next at the end', () => {
    expect(readingNeighbors(order, '/docs/quick-start')).toEqual({ prev: undefined, next: features });
    expect(readingNeighbors(order, '/docs/features/')).toEqual({ prev: quickStart, next: order[2] });
    expect(readingNeighbors(order, '/docs/changelog')).toEqual({ prev: order[3], next: undefined });
  });

  it('rejects a page outside the order', () => {
    expect(() => readingNeighbors(order, '/docs/nope')).toThrow(/not in it/);
  });
});

describe('sourceUrl', () => {
  it('links the GitHub editor or blob view on main', () => {
    expect(sourceUrl('site/src/content/docs/quick-start.mdx', 'edit')).toBe(
      'https://github.com/Nemikolh/devsandboxes/edit/main/site/src/content/docs/quick-start.mdx',
    );
    expect(sourceUrl('npm/devsandboxes/index.d.ts', 'view')).toBe('https://github.com/Nemikolh/devsandboxes/blob/main/npm/devsandboxes/index.d.ts');
  });
});
