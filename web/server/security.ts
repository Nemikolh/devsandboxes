// The door's checks: the daemon socket acts as the user on every sandbox, so only a browser whose
// device cookie the daemon verifies gets past the door. A `Host` that is a loopback name or one of
// this machine's own addresses stops DNS rebinding (a rebound name is neither); an exact `Origin`
// on writes stops other sites (SameSite doesn't: every localhost port is one site).

import type { IncomingMessage } from 'node:http';

export const COOKIE = 'devsandbox_web';
export const PAIR_COOKIE = 'devsandbox_pair';

const DEVICE_MAX_AGE = 400 * 24 * 60 * 60;
const PAIR_MAX_AGE = 5 * 60;
const PAIR_PATH = '/api/pair';

const LOOPBACK_HOSTS = new Set(['127.0.0.1', 'localhost', '[::1]']);

export function hostAllowed(host: string | undefined, own: ReadonlySet<string>): boolean {
  if (!host) return false;
  const name = (host.startsWith('[') ? host.slice(0, host.indexOf(']') + 1) : host.split(':')[0]).toLowerCase();
  return LOOPBACK_HOSTS.has(name) || own.has(name);
}

export function clientAddress(req: IncomingMessage): string {
  return (req.socket.remoteAddress ?? 'unknown').replace(/^::ffff:/, '');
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

export function deviceCookie(token: string): string {
  return `${COOKIE}=${token}; HttpOnly; SameSite=Strict; Path=/; Max-Age=${DEVICE_MAX_AGE}`;
}

export function pairCookie(id: string, secret: string): string {
  return `${PAIR_COOKIE}=${id}.${secret}; HttpOnly; SameSite=Strict; Path=${PAIR_PATH}; Max-Age=${PAIR_MAX_AGE}`;
}

export function clearPairCookie(): string {
  return `${PAIR_COOKIE}=; HttpOnly; SameSite=Strict; Path=${PAIR_PATH}; Max-Age=0`;
}

export function parsePairCookie(value: string | undefined): { id: string; secret: string } | null {
  const dot = value?.indexOf('.') ?? -1;
  if (value === undefined || dot <= 0 || dot === value.length - 1) return null;
  return { id: value.slice(0, dot), secret: value.slice(dot + 1) };
}
