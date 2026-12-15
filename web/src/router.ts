// The page's routes, in the URL so back, reload and links work: `/` the dashboard, `/activity`
// its Activity pane (a phone's; a wide screen shows it beside the sandboxes), `/t/<instance>/<session>`
// a terminal. Anything else is the dashboard.

import { h, type ComponentChildren } from 'preact';
import { useEffect, useState } from 'preact/hooks';
import { SESSION_ID } from '../shared/session.ts';

export type Route = { page: 'dashboard' } | { page: 'activity' } | { page: 'terminal'; instance: string; session: string };

export const DASHBOARD: Route = { page: 'dashboard' };
const NAVIGATED = 'devsandbox:navigate';

export function parseRoute(pathname: string): Route {
  const parts = pathname.split('/').filter((p) => p !== '');
  if (parts.length === 1 && parts[0] === 'activity') return { page: 'activity' };
  if (parts.length === 3 && parts[0] === 't') {
    let instance: string;
    try {
      instance = decodeURIComponent(parts[1]);
    } catch {
      return DASHBOARD;
    }
    if (instance !== '' && SESSION_ID.test(parts[2])) return { page: 'terminal', instance, session: parts[2] };
  }
  return DASHBOARD;
}

export function routePath(route: Route): string {
  switch (route.page) {
    case 'dashboard':
      return '/';
    case 'activity':
      return '/activity';
    case 'terminal':
      return `/t/${encodeURIComponent(route.instance)}/${route.session}`;
  }
}

export function navigate(route: Route, { replace = false } = {}): void {
  const path = routePath(route);
  if (path === location.pathname) return;
  if (replace) history.replaceState(null, '', path);
  else history.pushState(null, '', path);
  window.dispatchEvent(new Event(NAVIGATED));
}

export function useRoute(): Route {
  const [route, setRoute] = useState(() => parseRoute(location.pathname));
  useEffect(() => {
    const update = () => setRoute(parseRoute(location.pathname));
    window.addEventListener('popstate', update);
    window.addEventListener(NAVIGATED, update);
    return () => {
      window.removeEventListener('popstate', update);
      window.removeEventListener(NAVIGATED, update);
    };
  }, []);
  return route;
}

export function sameRoute(a: Route, b: Route): boolean {
  return routePath(a) === routePath(b);
}

interface LinkProps {
  to: Route;
  class?: string;
  title?: string;
  'aria-label'?: string;
  'aria-current'?: 'page' | undefined;
  onNavigate?: () => void;
  children?: ComponentChildren;
}

export function Link({ to, onNavigate, children, ...rest }: LinkProps) {
  return h(
    'a',
    {
      ...rest,
      href: routePath(to),
      onClick: (e: MouseEvent) => {
        if (e.defaultPrevented || e.button !== 0 || e.metaKey || e.ctrlKey || e.shiftKey || e.altKey) return;
        e.preventDefault();
        navigate(to);
        onNavigate?.();
      },
    },
    children,
  );
}
