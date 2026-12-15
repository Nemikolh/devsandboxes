// The server's routes. The page and its assets need no cookie; under `/api/`, only the door does:
// `/api/me` (is this browser a paired device), `/api/pair` (open a pairing request: its code in
// the body, its id and secret in a cookie scoped to `/api/pair`) and `/api/pair/wait` (the device
// cookie once approved; never the token in a body). Every other route needs a device cookie the
// daemon verifies: `/api/events` streams the state (SSE), `/api/actions` starts a verb,
// `/api/sessions/end` ends a terminal's helper session, `/api/address` is the plain address a
// phone opens. Writes also need the page's own `Origin`. An unreachable daemon answers 503, never
// 401: a browser isn't unpaired because the daemon is away.

import type { IncomingMessage, ServerResponse } from 'node:http';
import type { Api } from 'devsandboxes';
import { actions, status } from '../shared/status.ts';
import { SESSION_ID } from '../shared/session.ts';
import {
  VERBS,
  type ActionRequest,
  type Address,
  type EndSessionRequest,
  type Me,
  type PairBusy,
  type PairOpened,
  type PairWaited,
  type State,
  type Unpaired,
  type Verb,
} from '../shared/wire.ts';
import { message, using, type Connect, type Watcher } from './daemon.ts';
import { deviceName, TooManyVerifies, type Devices } from './devices.ts';
import { Busy, type Jobs } from './jobs.ts';
import type { Sessions } from './sessions.ts';
import {
  clearPairCookie,
  clientAddress,
  COOKIE,
  cookie,
  deviceCookie,
  hostAllowed,
  PAIR_COOKIE,
  pairCookie,
  parsePairCookie,
  sameOrigin,
} from './security.ts';

export type Handler = (req: IncomingMessage, res: ServerResponse) => void;

export interface AppOptions {
  watcher: Watcher;
  jobs: Jobs;
  sessions: Sessions;
  endSession: (root: string, instance: string, session: string) => Promise<void>;
  hosts: () => ReadonlySet<string>;
  devices: Devices;
  daemon: Connect;
  address: () => string | null;
  assets: Handler;
}

const BODY_LIMIT = 4096;
const WRITES: Record<string, 'action' | 'end' | 'pair' | 'wait'> = {
  '/api/actions': 'action',
  '/api/sessions/end': 'end',
  '/api/pair': 'pair',
  '/api/pair/wait': 'wait',
};
const HEARTBEAT_MS = 25_000;
export const MAX_WAITS_PER_ADDRESS = 2;

export function app(o: AppOptions): Handler {
  const { watcher, jobs, sessions, endSession, hosts, devices, assets } = o;
  const waits = new Map<string, number>();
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

  async function api(req: IncomingMessage, res: ServerResponse, url: URL): Promise<void> {
    const write = WRITES[url.pathname];
    if (write) {
      if (req.method !== 'POST') return json(res, 405, { error: 'POST only' });
      if (!sameOrigin(req.headers.origin, req.headers.host)) return json(res, 403, { error: 'cross-origin request refused' });
    }
    if (write === 'pair') return pair(req, res, o.daemon);
    if (write === 'wait') return wait(req, res, o.daemon, waits);

    const token = cookie(req.headers.cookie, COOKIE);
    let device: string | null;
    let generation: number;
    try {
      ({ device, generation } = await devices.device(token, clientAddress(req)));
    } catch (e) {
      if (e instanceof TooManyVerifies) return json(res, 429, { error: e.message, retryAfter: 1 } satisfies PairBusy);
      return unreachable(res, e);
    }
    if (url.pathname === '/api/me' && req.method === 'GET') {
      if (device !== null) return json(res, 200, { device } satisfies Me);
      return json(res, 401, { paired: false, stale: token !== undefined } satisfies Unpaired);
    }
    if (device === null || token === undefined) return json(res, 401, { error: 'this browser is not paired' });

    if (url.pathname === '/api/events' && req.method === 'GET') {
      return events(req, res, state, jobs, [watcher, jobs, sessions], () => devices.track(token, generation, () => res.end()));
    }
    if (url.pathname === '/api/address' && req.method === 'GET') return json(res, 200, { url: o.address() } satisfies Address);
    if (write === 'action') return action(req, res, state, jobs);
    if (write === 'end') return end(req, res, state, endAndRefresh);
    json(res, 404, { error: 'no such route' });
  }

  return (req, res) => {
    if (!hostAllowed(req.headers.host, hosts())) return text(res, 421, "devsandbox web answers on this machine's own addresses only");
    const url = new URL(req.url ?? '/', 'http://localhost');
    if (!url.pathname.startsWith('/api/')) return assets(req, res);
    void api(req, res, url).catch((e) => {
      if (!res.headersSent) json(res, 500, { error: message(e) });
    });
  };
}

async function pair(req: IncomingMessage, res: ServerResponse, daemon: Connect): Promise<void> {
  const name = deviceName(req.headers['user-agent']);
  let opened;
  try {
    opened = await using(daemon, (api) => api.call('webPairing.open', { name, address: clientAddress(req) }));
  } catch (e) {
    return daemonError(res, e);
  }
  json(res, 200, { code: opened.code, name } satisfies PairOpened, { 'set-cookie': pairCookie(opened.id, opened.secret) });
}

async function wait(req: IncomingMessage, res: ServerResponse, daemon: Connect, waits: Map<string, number>): Promise<void> {
  const request = parsePairCookie(cookie(req.headers.cookie, PAIR_COOKIE));
  if (!request) return json(res, 200, { state: 'unknown' } satisfies PairWaited, { 'set-cookie': clearPairCookie() });
  const address = clientAddress(req);
  const waiting = waits.get(address) ?? 0;
  if (waiting >= MAX_WAITS_PER_ADDRESS) {
    return json(res, 429, { error: 'too many pairing waits from this address', retryAfter: 1 } satisfies PairBusy);
  }
  waits.set(address, waiting + 1);
  let api: Api | null = null;
  const hangUp = () => void api?.close().catch(() => {});
  res.on('close', hangUp);
  try {
    api = await daemon();
    const waited = await api.call('webPairing.wait', request);
    if (waited.state === 'approved' && waited.token) {
      return json(res, 200, { state: 'approved' } satisfies PairWaited, {
        'set-cookie': [deviceCookie(waited.token), clearPairCookie()],
      });
    }
    const state = waited.state === 'approved' ? 'unknown' : waited.state;
    json(res, 200, { state } satisfies PairWaited, state === 'pending' ? {} : { 'set-cookie': clearPairCookie() });
  } catch (e) {
    if (!res.destroyed) daemonError(res, e);
  } finally {
    res.off('close', hangUp);
    hangUp();
    const left = (waits.get(address) ?? 1) - 1;
    if (left > 0) waits.set(address, left);
    else waits.delete(address);
  }
}

function daemonError(res: ServerResponse, e: unknown): void {
  const code = (e as { code?: unknown }).code;
  const why = message(e).replace(/^devsandbox [\w.]+: /, '');
  if (code === 'busy') return json(res, 429, { error: why, retryAfter: retryAfter(why) } satisfies PairBusy);
  if (code === 'invalid') return json(res, 400, { error: why });
  unreachable(res, e);
}

function unreachable(res: ServerResponse, e: unknown): void {
  json(res, 503, { error: `the devsandbox daemon: ${message(e).replace(/^devsandbox [\w.]+: /, '')}` });
}

export function retryAfter(why: string): number | null {
  const seconds = /retry in (\d+)\s*s\b/.exec(why)?.[1];
  return seconds === undefined ? null : Number(seconds);
}

interface Changes {
  on(event: 'change', listener: () => void): unknown;
  off(event: 'change', listener: () => void): unknown;
}

function events(
  req: IncomingMessage,
  res: ServerResponse,
  state: () => State,
  jobs: Jobs,
  sources: Changes[],
  track: () => () => void,
): void {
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
  const untrack = track();
  req.on('close', () => {
    untrack();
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

function json(res: ServerResponse, code: number, value: unknown, headers: Record<string, string | string[]> = {}): void {
  res.writeHead(code, { 'content-type': 'application/json', 'cache-control': 'no-store', ...headers });
  res.end(JSON.stringify(value));
}

function text(res: ServerResponse, code: number, body: string): void {
  res.writeHead(code, { 'content-type': 'text/plain; charset=utf-8', 'cache-control': 'no-store' });
  res.end(body);
}
