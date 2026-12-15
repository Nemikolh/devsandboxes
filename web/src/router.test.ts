import { describe, expect, it } from 'vitest';
import { DASHBOARD, parseRoute, routePath, type Route } from './router.ts';

describe('routes', () => {
  it('round-trips every route, an instance name with any character included', () => {
    const routes: Route[] = [
      DASHBOARD,
      { page: 'activity' },
      { page: 'terminal', instance: 'web-1', session: '1797262784-0a1f' },
      { page: 'terminal', instance: 'my.app/x y', session: '1797262784-0a1f' },
    ];
    for (const r of routes) expect(parseRoute(routePath(r))).toEqual(r);
    expect(routePath(routes[3])).toBe('/t/my.app%2Fx%20y/1797262784-0a1f');
  });

  it('takes anything it does not know, or a malformed terminal, for the dashboard', () => {
    for (const path of ['/', '', '/nope', '/t/web-1', '/t/web-1/../x', '/t//1797262784-0a1f', '/t/%E0%A4%A/1797262784-0a1f', '/activity/x']) {
      expect(parseRoute(path)).toEqual(DASHBOARD);
    }
    expect(parseRoute('/activity/')).toEqual({ page: 'activity' });
  });
});
