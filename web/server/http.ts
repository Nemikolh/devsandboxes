// The server's routes. `/?token=…` (the printed link) and `/pair?code=…` (a one-time pairing code,
// the QR a phone scans) trade for the session cookie; every other request needs that cookie.
// `/api/events` streams the state (SSE), `/api/actions` starts a verb, `/api/sessions/end` ends a
// terminal's helper session, `/api/pairings` mints a pairing link; writes also need the page's own
// `Origin`.

import type { IncomingMessage, ServerResponse } from 'node:http';
import { actions, status } from '../shared/status.ts';
import { SESSION_ID } from '../shared/session.ts';
import { VERBS, type ActionRequest, type EndSessionRequest, type State, type Verb } from '../shared/wire.ts';
import type { Watcher } from './daemon.ts';
import { Busy, type Jobs } from './jobs.ts';
import type { Pairings } from './pairing.ts';
import type { Sessions } from './sessions.ts';
import { COOKIE, cookie, hostAllowed, sameOrigin, sessionCookie, tokenMatches } from './security.ts';

export type Handler = (req: IncomingMessage, res: ServerResponse) => void;

export interface AppOptions {
  token: string;
  watcher: Watcher;
  jobs: Jobs;
  sessions: Sessions;
  endSession: (root: string, instance: string, session: string) => Promise<void>;
  hosts: () => ReadonlySet<string>;
  pairings: Pairings;
  pairUrl: (code: string) => string | null;
  assets: Handler;
}

const BODY_LIMIT = 4096;
const WRITES: Record<string, 'action' | 'end' | 'pair'> = {
  '/api/actions': 'action',
  '/api/sessions/end': 'end',
  '/api/pairings': 'pair',
};
const HEARTBEAT_MS = 25_000;

export function app({ token, watcher, jobs, sessions, endSession, hosts, pairings, pairUrl, assets }: AppOptions): Handler {
  const state = (): State => ({
    daemon: { connected: watcher.connected, error: watcher.error },
    ...watcher.view(),
    jobs: jobs.list(),
    sessions: sessions.view(),
  });
  const endAndRefresh: AppOptions['endSession'] = async (...args) => {
    await endSession(...args);
    void sessions.refresh();
  };

  return (req, res) => {
    const host = req.headers.host;
    if (!hostAllowed(host, hosts())) return text(res, 421, "devsandbox web answers on this machine's own addresses only");
    const url = new URL(req.url ?? '/', 'http://localhost');

    if (url.pathname === '/pair') {
      if (!pairings.redeem(url.searchParams.get('code'))) {
        return text(res, 403, 'This pairing code was used or has expired: show a new one with "Pair a phone" on the dashboard, or press Enter where `pnpm start` runs.');
      }
      res.writeHead(303, { 'set-cookie': sessionCookie(token), location: '/' });
      return void res.end();
    }
    if (url.searchParams.has('token')) {
      if (!tokenMatches(url.searchParams.get('token') ?? undefined, token)) return text(res, 403, 'wrong token');
      res.writeHead(303, { 'set-cookie': sessionCookie(token), location: '/' });
      return void res.end();
    }
    if (!tokenMatches(cookie(req.headers.cookie, COOKIE), token)) {
      return text(res, 401, 'Open the link `pnpm start` printed in its terminal, or scan its QR code.');
    }

    if (url.pathname === '/api/events' && req.method === 'GET') return events(req, res, state, jobs, [watcher, jobs, sessions]);
    const write = WRITES[url.pathname];
    if (write) {
      if (req.method !== 'POST') return json(res, 405, { error: 'POST only' });
      if (!sameOrigin(req.headers.origin, host)) return json(res, 403, { error: 'cross-origin request refused' });
      if (write === 'pair') return pair(res, pairings, pairUrl);
      const handle = write === 'action' ? action(req, res, state, jobs) : end(req, res, state, endAndRefresh);
      return void handle.catch((e) => {
        if (!res.headersSent) json(res, 500, { error: e instanceof Error ? e.message : String(e) });
      });
    }
    if (url.pathname.startsWith('/api/')) return json(res, 404, { error: 'no such route' });
    assets(req, res);
  };
}

function pair(res: ServerResponse, pairings: Pairings, pairUrl: AppOptions['pairUrl']): void {
  const { code, expires } = pairings.mint();
  const url = pairUrl(code);
  if (url === null) return json(res, 409, { error: 'this machine has no network address a phone could reach' });
  json(res, 200, { url, expires });
}

interface Changes {
  on(event: 'change', listener: () => void): unknown;
  off(event: 'change', listener: () => void): unknown;
}

function events(req: IncomingMessage, res: ServerResponse, state: () => State, jobs: Jobs, sources: Changes[]): void {
  res.writeHead(200, { 'content-type': 'text/event-stream', 'cache-control': 'no-store', connection: 'keep-alive' });
  const send = (event: string, data: unknown) => res.write(`event: ${event}\ndata: ${JSON.stringify(data)}\n\n`);
  send('state', state());
  for (const job of jobs.list()) send('output', { job: job.id, data: jobs.output(job.id) });

  let queued = false;
  const changed = () => {
    if (queued) return;
    queued = true;
    setImmediate(() => {
      queued = false;
      send('state', state());
    });
  };
  const output = (o: unknown) => send('output', o);
  const heartbeat = setInterval(() => res.write(': ping\n\n'), HEARTBEAT_MS);
  for (const source of sources) source.on('change', changed);
  jobs.on('output', output);
  req.on('close', () => {
    clearInterval(heartbeat);
    for (const source of sources) source.off('change', changed);
    jobs.off('output', output);
  });
}

async function action(req: IncomingMessage, res: ServerResponse, state: () => State, jobs: Jobs): Promise<void> {
  let body: unknown;
  try {
    body = JSON.parse(await read(req));
  } catch {
    return json(res, 400, { error: 'expected a JSON body' });
  }
  const request = parseAction(body);
  if (typeof request === 'string') return json(res, 400, { error: request });
  const row = state().instances.find((i) => i.name === request.instance);
  if (!row || row.root === null) return json(res, 404, { error: `no instance \`${request.instance}\`` });
  if (!actions(row).includes(request.verb)) {
    return json(res, 409, { error: `can't ${request.verb} \`${row.name}\` while it's ${status(row).label}` });
  }
  try {
    json(res, 202, { job: jobs.start(request.verb, row.name, row.root) });
  } catch (e) {
    if (e instanceof Busy) return json(res, 409, { error: e.message });
    throw e;
  }
}

async function end(
  req: IncomingMessage,
  res: ServerResponse,
  state: () => State,
  endSession: AppOptions['endSession'],
): Promise<void> {
  let body: unknown;
  try {
    body = JSON.parse(await read(req));
  } catch {
    return json(res, 400, { error: 'expected a JSON body' });
  }
  const request = parseEndSession(body);
  if (typeof request === 'string') return json(res, 400, { error: request });
  const row = state().instances.find((i) => i.name === request.instance);
  if (!row || row.root === null) return json(res, 404, { error: `no instance \`${request.instance}\`` });
  await endSession(row.root, row.name, request.session);
  json(res, 200, { ok: true });
}

export function parseEndSession(body: unknown): EndSessionRequest | string {
  if (typeof body !== 'object' || body === null) return 'expected an object';
  const { instance, session } = body as Record<string, unknown>;
  if (typeof instance !== 'string' || instance === '') return 'instance must be a name';
  if (typeof session !== 'string' || !SESSION_ID.test(session)) return 'session must be <unix secs:010>-<4 hex>';
  return { instance, session };
}

export function parseAction(body: unknown): ActionRequest | string {
  if (typeof body !== 'object' || body === null) return 'expected an object';
  const { verb, instance } = body as Record<string, unknown>;
  if (!VERBS.includes(verb as Verb)) return `verb must be one of ${VERBS.join(', ')}`;
  if (typeof instance !== 'string' || instance === '') return 'instance must be a name';
  return { verb: verb as Verb, instance };
}

function read(req: IncomingMessage): Promise<string> {
  return new Promise((resolve, reject) => {
    let body = '';
    req.setEncoding('utf8');
    req.on('data', (chunk: string) => {
      body += chunk;
      if (body.length > BODY_LIMIT) {
        reject(new Error('body too large'));
        req.destroy();
      }
    });
    req.on('end', () => resolve(body));
    req.on('error', reject);
  });
}

function json(res: ServerResponse, code: number, value: unknown): void {
  res.writeHead(code, { 'content-type': 'application/json', 'cache-control': 'no-store' });
  res.end(JSON.stringify(value));
}

function text(res: ServerResponse, code: number, body: string): void {
  res.writeHead(code, { 'content-type': 'text/plain; charset=utf-8', 'cache-control': 'no-store' });
  res.end(body);
}
