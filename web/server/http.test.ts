import { createServer, request, type Server } from 'node:http';
import type { AddressInfo } from 'node:net';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { Watcher } from './daemon.ts';
import { FakeApi, row } from './fake.ts';
import { app, parseAction } from './http.ts';
import { Jobs } from './jobs.ts';
import { Pairings } from './pairing.ts';
import { Sessions } from './sessions.ts';

const TOKEN = 'secret-token';

let server: Server;
let base: string;
let watcherApi: FakeApi;
let jobApi: FakeApi;
let watcher: Watcher;
let ended: string[][];
let pairings: Pairings;
let listed: number;
let sessions: Sessions;

beforeEach(async () => {
  watcherApi = new FakeApi({ 'roots.list': () => [{ root: '/cfg', sandboxes: [{ name: 'web' }], error: null }] });
  jobApi = new FakeApi();
  watcher = new Watcher(async () => watcherApi.asApi());
  watcher.start();
  await vi.waitFor(() => expect(watcher.connected).toBe(true));
  watcherApi.emit('instances.snapshot', {
    dir: '/cfg',
    instances: [row('web-1'), row('web-2', { status: { state: 'exited', text: 'Exited (0)' } })],
    sandboxes: [],
    services: [],
    sandbox_count: 1,
    runtime_name: 'docker',
    runtime_version: null,
    error: null,
    no_runtime: false,
    depth: 'listing',
    thread_children: {},
  });
  const jobs = new Jobs(async () => jobApi.asApi(), {});
  ended = [];
  const endSession = async (...args: string[]) => void ended.push(args);
  pairings = new Pairings();
  listed = 0;
  sessions = new Sessions(
    () => watcher.view().instances,
    async () => {
      listed++;
      return { 'web-1': ['1797262784-0a1f running detached 2026-12-15T08:06:22Z env TERM=xterm-256color COLORTERM=truecolor zidane'] };
    },
  );
  server = createServer(
    app({
      token: TOKEN,
      watcher,
      jobs,
      sessions,
      endSession,
      hosts: () => new Set(['192.168.0.237']),
      pairings,
      pairUrl: (code) => `http://192.168.0.237:7690/pair?code=${code}`,
      assets: (_, res) => res.end('page'),
    }),
  );
  await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve));
  base = `http://127.0.0.1:${(server.address() as AddressInfo).port}`;
});

afterEach(async () => {
  server.closeAllConnections();
  await new Promise((resolve) => server.close(resolve));
  await watcher.stop();
});

const authed = { cookie: `devsandbox_web=${TOKEN}` };
const post = (body: unknown, headers: Record<string, string> = {}, path = '/api/actions') =>
  fetch(`${base}${path}`, {
    method: 'POST',
    headers: { ...authed, origin: base, 'content-type': 'application/json', ...headers },
    body: JSON.stringify(body),
  });

describe('the door', () => {
  it('trades the token for a session cookie, and refuses a wrong one', async () => {
    const ok = await fetch(`${base}/?token=${TOKEN}`, { redirect: 'manual' });
    expect([ok.status, ok.headers.get('location')]).toEqual([303, '/']);
    expect(ok.headers.get('set-cookie')).toBe(`devsandbox_web=${TOKEN}; HttpOnly; SameSite=Strict; Path=/`);
    expect((await fetch(`${base}/?token=nope`)).status).toBe(403);
  });

  it('wants the cookie for the page and the API', async () => {
    expect((await fetch(`${base}/`)).status).toBe(401);
    expect((await fetch(`${base}/api/events`)).status).toBe(401);
    expect(await (await fetch(`${base}/`, { headers: authed })).text()).toBe('page');
  });

  it("refuses a request naming another host, as a rebound DNS name would, and admits this machine's addresses", async () => {
    const status = (host: string) =>
      new Promise<number | undefined>((resolve, reject) => {
        const req = request(`${base}/`, { headers: { ...authed, host } }, (res) => {
          res.resume();
          resolve(res.statusCode);
        });
        req.on('error', reject).end();
      });
    expect(await status('evil.example')).toBe(421);
    expect(await status('192.168.0.237:7690')).toBe(200);
  });

  it('lets a pairing code in once, with the same session cookie as the token', async () => {
    const { code } = pairings.mint();
    const first = await fetch(`${base}/pair?code=${code}`, { redirect: 'manual' });
    expect([first.status, first.headers.get('location'), first.headers.get('set-cookie')]).toEqual([
      303,
      '/',
      `devsandbox_web=${TOKEN}; HttpOnly; SameSite=Strict; Path=/`,
    ]);
    expect((await fetch(`${base}/pair?code=${code}`, { redirect: 'manual' })).status).toBe(403);
    expect((await fetch(`${base}/pair`, { redirect: 'manual' })).status).toBe(403);
  });
});

describe('/api/actions', () => {
  it('starts a verb the instance offers', async () => {
    const res = await post({ verb: 'stop', instance: 'web-1' });
    expect(res.status).toBe(202);
    expect((await res.json()).job).toMatchObject({ verb: 'stop', instance: 'web-1', root: '/cfg' });
    await vi.waitFor(() => expect(jobApi.calls[0]?.method).toBe('stop'));
  });

  it('refuses another origin', async () => {
    expect((await post({ verb: 'stop', instance: 'web-1' }, { origin: 'http://localhost:5173' })).status).toBe(403);
    expect(jobApi.calls).toEqual([]);
  });

  it('refuses a verb the state doesn\'t offer, and unknown instances', async () => {
    const stopped = await post({ verb: 'stop', instance: 'web-2' });
    expect([stopped.status, (await stopped.json()).error]).toEqual([409, "can't stop `web-2` while it's stopped"]);
    expect((await post({ verb: 'start', instance: 'nope' })).status).toBe(404);
    expect((await post({ verb: 'rm', instance: 'web-1' })).status).toBe(400);
  });
});

describe('/api/sessions/end', () => {
  it("ends the session in the instance's root", async () => {
    const res = await post({ instance: 'web-1', session: '1797262784-0a1f' }, {}, '/api/sessions/end');
    expect(res.status).toBe(200);
    expect(ended).toEqual([['/cfg', 'web-1', '1797262784-0a1f']]);
    await vi.waitFor(() => expect(listed).toBe(1));
  });

  it('refuses another origin and a malformed session id', async () => {
    const body = { instance: 'web-1', session: '1797262784-0a1f' };
    expect((await post(body, { origin: 'http://localhost:5173' }, '/api/sessions/end')).status).toBe(403);
    expect((await post({ ...body, session: '../x' }, {}, '/api/sessions/end')).status).toBe(400);
    expect(ended).toEqual([]);
  });
});

describe('/api/pairings', () => {
  it('mints a one-time link from the page, which then lets a phone in', async () => {
    const res = await post({}, {}, '/api/pairings');
    const { url, expires } = (await res.json()) as { url: string; expires: number };
    expect(url).toMatch(/^http:\/\/192\.168\.0\.237:7690\/pair\?code=[\w-]{22}$/);
    expect(expires).toBeGreaterThan(Date.now());
    const code = new URL(url).searchParams.get('code');
    expect((await fetch(`${base}/pair?code=${code}`, { redirect: 'manual' })).status).toBe(303);
  });

  it('wants the cookie and the page origin', async () => {
    expect((await post({}, { cookie: '' }, '/api/pairings')).status).toBe(401);
    expect((await post({}, { origin: 'http://evil.example' }, '/api/pairings')).status).toBe(403);
  });
});

describe('/api/events', () => {
  it('sends the state first', async () => {
    const res = await fetch(`${base}/api/events`, { headers: authed });
    const reader = res.body!.getReader();
    const { value } = await reader.read();
    const text = new TextDecoder().decode(value);
    expect(text.startsWith('event: state\n')).toBe(true);
    const state = JSON.parse(text.split('\n')[1].slice('data: '.length));
    expect(state.instances.map((i: { name: string }) => i.name)).toEqual(['web-1', 'web-2']);
    expect(state.sessions).toEqual({});
    await reader.cancel();
  });

  it('sends the state again when the sessions change', async () => {
    const res = await fetch(`${base}/api/events`, { headers: authed });
    const reader = res.body!.getReader();
    await reader.read();
    await sessions.refresh();
    let text = '';
    while (!text.includes('"sessions":{"web-1"')) text += new TextDecoder().decode((await reader.read()).value);
    expect(text).toContain('"program":"zidane"');
    await reader.cancel();
  });
});

describe('parseAction', () => {
  it('wants a known verb and a name', () => {
    expect(parseAction({ verb: 'start', instance: 'a' })).toEqual({ verb: 'start', instance: 'a' });
    expect(parseAction(null)).toBe('expected an object');
    expect(parseAction({ verb: 'start', instance: '' })).toBe('instance must be a name');
  });
});
