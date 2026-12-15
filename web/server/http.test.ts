import { createServer, request, type Server } from 'node:http';
import type { AddressInfo } from 'node:net';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { using, Watcher } from './daemon.ts';
import { Devices, MAX_VERIFIES_PER_ADDRESS } from './devices.ts';
import { FakeApi, row } from './fake.ts';
import { app, MAX_WAITS_PER_ADDRESS, parseAction, retryAfter } from './http.ts';
import { Jobs } from './jobs.ts';
import { Sessions } from './sessions.ts';

const TOKEN = 'd'.repeat(64);
const REVOKED = 'e'.repeat(64);

let server: Server;
let base: string;
let watcherApi: FakeApi;
let jobApi: FakeApi;
let doorApi: FakeApi;
let daemonDown: boolean;
let known: Map<string, string>;
let watcher: Watcher;
let ended: string[][];
let listed: number;
let sessions: Sessions;

function daemonError(code: string, message: string): Error {
  return Object.assign(new Error(message), { code });
}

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
  known = new Map([[TOKEN, 'D-1']]);
  daemonDown = false;
  doorApi = new FakeApi({
    'webDevices.verify': (p) => ({ device: known.get((p as { token: string }).token) ?? null }),
    'webPairing.open': () => ({ id: 'P-REQ', code: '482913', secret: 'req-secret' }),
    'webPairing.wait': () => ({ state: 'pending' }),
  });
  const daemon = async () => {
    if (daemonDown) throw new Error('devsandbox hello: the relay exited');
    return doorApi.asApi();
  };
  const devices = new Devices(async (token) => (await using(daemon, (api) => api.call('webDevices.verify', { token }))).device);
  watcher.on('devices', () => void devices.changed());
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
      watcher,
      jobs,
      sessions,
      endSession,
      hosts: () => new Set(['192.168.0.237']),
      devices,
      daemon,
      address: () => 'http://192.168.0.237:7690/',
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

const door = (path: string, headers: Record<string, string> = {}) =>
  fetch(`${base}${path}`, { method: 'POST', headers: { origin: base, 'user-agent': IPHONE, ...headers } });
const IPHONE =
  'Mozilla/5.0 (iPhone; CPU iPhone OS 18_1 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.1 Mobile/15E148 Safari/604.1';
const pairing = { cookie: 'devsandbox_pair=P-REQ.req-secret' };

describe('the door', () => {
  it('serves the page to anyone, and the API to a verified device only', async () => {
    expect(await (await fetch(`${base}/`)).text()).toBe('page');
    for (const path of ['/api/events', '/api/address', '/api/nope']) {
      expect((await fetch(`${base}${path}`)).status, path).toBe(401);
      expect((await fetch(`${base}${path}`, { headers: { cookie: `devsandbox_web=${REVOKED}` } })).status, path).toBe(401);
    }
    expect((await post({ verb: 'stop', instance: 'web-1' }, { cookie: '' })).status).toBe(401);
    expect(jobApi.calls).toEqual([]);
    expect(await (await fetch(`${base}/api/address`, { headers: authed })).json()).toEqual({ url: 'http://192.168.0.237:7690/' });
  });

  it('says on /api/me whether this browser is a device, and whether it sent a cookie the daemon disowns', async () => {
    const me = await fetch(`${base}/api/me`, { headers: authed });
    expect([me.status, await me.json()]).toEqual([200, { device: 'D-1' }]);
    const none = await fetch(`${base}/api/me`);
    expect([none.status, await none.json()]).toEqual([401, { paired: false, stale: false }]);
    const stale = await fetch(`${base}/api/me`, { headers: { cookie: `devsandbox_web=${REVOKED}` } });
    expect([stale.status, await stale.json()]).toEqual([401, { paired: false, stale: true }]);
  });

  it("calls a cookie not shaped like a device token unpaired without asking the daemon", async () => {
    const res = await fetch(`${base}/api/me`, { headers: { cookie: 'devsandbox_web=junk' } });
    expect([res.status, await res.json()]).toEqual([401, { paired: false, stale: true }]);
    expect(doorApi.calls).toEqual([]);
  });

  it('answers 429 past the verifies one address may have in flight', async () => {
    const held: Array<() => void> = [];
    doorApi.answers['webDevices.verify'] = () => new Promise((resolve) => held.push(() => resolve({ device: null })));
    const me = (i: number) => fetch(`${base}/api/me`, { headers: { cookie: `devsandbox_web=${i.toString(16).padStart(64, '0')}` } });
    const flying = Array.from({ length: MAX_VERIFIES_PER_ADDRESS }, (_, i) => me(i));
    await vi.waitFor(() => expect(held.length).toBe(MAX_VERIFIES_PER_ADDRESS));
    const refused = await me(99);
    expect([refused.status, (await refused.json()).retryAfter]).toEqual([429, 1]);
    held.forEach((r) => r());
    expect((await Promise.all(flying)).map((r) => r.status)).toEqual(Array(MAX_VERIFIES_PER_ADDRESS).fill(401));
  });

  it('answers 503, not 401, when the daemon is unreachable', async () => {
    daemonDown = true;
    expect((await fetch(`${base}/api/me`, { headers: authed })).status).toBe(503);
    expect((await fetch(`${base}/api/events`, { headers: authed })).status).toBe(503);
    expect((await door('/api/pair')).status).toBe(503);
    expect((await door('/api/pair/wait', pairing)).status).toBe(503);
  });

  it("opens a pairing request: the code in the body, the id and secret only in a cookie scoped to /api/pair", async () => {
    const res = await door('/api/pair');
    const body = await res.text();
    expect([res.status, JSON.parse(body)]).toEqual([200, { code: '482913', name: 'iPhone · Safari' }]);
    expect(body).not.toMatch(/P-REQ|req-secret/);
    expect(res.headers.get('set-cookie')).toBe('devsandbox_pair=P-REQ.req-secret; HttpOnly; SameSite=Strict; Path=/api/pair; Max-Age=300');
    expect(doorApi.calls.at(-1)).toEqual({ method: 'webPairing.open', params: { name: 'iPhone · Safari', address: '127.0.0.1' } });
  });

  it('refuses a pairing request from another origin', async () => {
    expect((await door('/api/pair', { origin: 'http://evil.example' })).status).toBe(403);
    expect((await door('/api/pair/wait', { ...pairing, origin: 'http://evil.example' })).status).toBe(403);
    expect(doorApi.calls).toEqual([]);
  });

  it('answers a limited request 429 with when to retry, and a bad name 400', async () => {
    doorApi.answers['webPairing.open'] = () => {
      throw daemonError('busy', 'devsandbox webPairing.open: 2 requests already open from this address: retry in 7s');
    };
    const busy = await door('/api/pair');
    expect([busy.status, await busy.json()]).toEqual([429, { error: '2 requests already open from this address: retry in 7s', retryAfter: 7 }]);
    doorApi.answers['webPairing.open'] = () => {
      throw daemonError('invalid', 'devsandbox webPairing.open: the name is empty');
    };
    expect((await door('/api/pair')).status).toBe(400);
    expect([retryAfter('the daemon is restarting: retry in 1s'), retryAfter('nope')]).toEqual([1, null]);
  });

  it('sets the device cookie once approved and clears the request, with no token in the body', async () => {
    doorApi.answers['webPairing.wait'] = () => ({ state: 'approved', token: 'new-token', device: 'D-2' });
    const res = await door('/api/pair/wait', pairing);
    const body = await res.text();
    expect([res.status, JSON.parse(body)]).toEqual([200, { state: 'approved' }]);
    expect(body).not.toMatch(/new-token|D-2/);
    expect(res.headers.getSetCookie()).toEqual([
      'devsandbox_web=new-token; HttpOnly; SameSite=Strict; Path=/; Max-Age=34560000',
      'devsandbox_pair=; HttpOnly; SameSite=Strict; Path=/api/pair; Max-Age=0',
    ]);
    expect(doorApi.calls.at(-1)).toEqual({ method: 'webPairing.wait', params: { id: 'P-REQ', secret: 'req-secret' } });
  });

  it('passes denied, expired and pending on, clearing the request once it ended', async () => {
    for (const state of ['denied', 'expired', 'unknown', 'pending']) {
      doorApi.answers['webPairing.wait'] = () => ({ state });
      const res = await door('/api/pair/wait', pairing);
      expect(await res.json()).toEqual({ state });
      expect(res.headers.get('set-cookie'), state).toBe(
        state === 'pending' ? null : 'devsandbox_pair=; HttpOnly; SameSite=Strict; Path=/api/pair; Max-Age=0',
      );
    }
    const none = await door('/api/pair/wait');
    expect(await none.json()).toEqual({ state: 'unknown' });
  });

  it(`lets one address wait on at most ${MAX_WAITS_PER_ADDRESS} requests at once`, async () => {
    const answers: Array<(v: unknown) => void> = [];
    doorApi.answers['webPairing.wait'] = () => new Promise((resolve) => answers.push(resolve));
    const waiting = Array.from({ length: MAX_WAITS_PER_ADDRESS }, () => door('/api/pair/wait', pairing));
    await vi.waitFor(() => expect(answers.length).toBe(MAX_WAITS_PER_ADDRESS));
    const refused = await door('/api/pair/wait', pairing);
    expect([refused.status, (await refused.json()).retryAfter]).toEqual([429, 1]);
    for (const answer of answers) answer({ state: 'pending' });
    await Promise.all(waiting);
    doorApi.answers['webPairing.wait'] = () => ({ state: 'pending' });
    expect((await door('/api/pair/wait', pairing)).status).toBe(200);
  });

  it('closes a revoked device\'s event stream, and refuses its next request', async () => {
    const res = await fetch(`${base}/api/events`, { headers: authed });
    const reader = res.body!.getReader();
    await reader.read();
    known.delete(TOKEN);
    watcherApi.emit('webDevices.changed', {});
    while (!(await reader.read()).done);
    expect((await fetch(`${base}/api/events`, { headers: authed })).status).toBe(401);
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
