// The door's checks: the daemon socket acts as the user on every sandbox, so only a browser holding
// the session cookie (the printed token, or a redeemed pairing code) gets through. A `Host` that is
// a loopback name or one of this machine's own addresses stops DNS rebinding (a rebound name is
// neither); an exact `Origin` on writes stops other sites (SameSite doesn't: every localhost port
// is one site).

import { timingSafeEqual } from 'node:crypto';

export const COOKIE = 'devsandbox_web';

const LOOPBACK_HOSTS = new Set(['127.0.0.1', 'localhost', '[::1]']);

export function hostAllowed(host: string | undefined, own: ReadonlySet<string>): boolean {
  if (!host) return false;
  const name = (host.startsWith('[') ? host.slice(0, host.indexOf(']') + 1) : host.split(':')[0]).toLowerCase();
  return LOOPBACK_HOSTS.has(name) || own.has(name);
}

export function sameOrigin(origin: string | undefined, host: string | undefined): boolean {
  return origin !== undefined && host !== undefined && origin === `http://${host}`;
}

export function cookie(header: string | undefined, name: string): string | undefined {
  for (const part of (header ?? '').split(';')) {
    const eq = part.indexOf('=');
    if (eq !== -1 && part.slice(0, eq).trim() === name) return part.slice(eq + 1).trim();
  }
  return undefined;
}

export function tokenMatches(given: string | undefined, token: string): boolean {
  if (given === undefined) return false;
  const a = Buffer.from(given);
  const b = Buffer.from(token);
  return a.length === b.length && timingSafeEqual(a, b);
}

export function sessionCookie(token: string): string {
  return `${COOKIE}=${token}; HttpOnly; SameSite=Strict; Path=/`;
}
