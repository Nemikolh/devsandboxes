import type { InstancesSnapshot, RootCandidate } from 'devsandboxes';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { FakeApi, row } from './fake.ts';
import { atLeast, merge, requireDaemon, Watcher } from './daemon.ts';

const candidate = (root: string, extra: Partial<RootCandidate> = {}): RootCandidate => ({
  root,
  sandboxes: [{ name: 'web' }],
  error: null,
  ...extra,
});

const snapshot = (dir: string, instances = [row('web-1')]): InstancesSnapshot => ({
  dir,
  instances,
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

describe('merge', () => {
  it('keeps one row per instance and fills a missing root with the watched one', () => {
    const view = merge(
      [candidate('/a'), candidate('/b')],
      new Map([
        ['/a', snapshot('/a', [row('z', { root: null }), row('m')])],
        ['/b', snapshot('/b', [row('m')])],
      ]),
      new Map(),
    );
    expect(view.instances.map((i) => [i.name, i.root])).toEqual([
      ['m', '/cfg'],
      ['z', '/a'],
    ]);
  });

  it('reports a root error, else a watch error, and the snapshot error apart', () => {
    const view = merge(
      [candidate('/a', { error: 'no config' }), candidate('/b'), candidate('/c')],
      new Map([['/c', { ...snapshot('/c'), error: 'docker is down' }]]),
      new Map([['/b', 'not-found']]),
    );
    expect(view.roots.map((r) => [r.error, r.snapshotError])).toEqual([
      ['no config', null],
      ['not-found', null],
      [null, 'docker is down'],
    ]);
  });
});

describe('requireDaemon', () => {
  it('hangs up on a daemon older than the API the dashboard uses, saying what to do', async () => {
    const old = new FakeApi();
    old.daemon.version = '0.9.0';
    await expect(requireDaemon(async () => old.asApi())()).rejects.toThrow(
      'the devsandbox daemon is 0.9.0, this dashboard needs 0.10.0 or later',
    );
    expect(old.closed).toBe(true);
    const current = new FakeApi();
    expect(await requireDaemon(async () => current.asApi())()).toBe(current);
  });

  it('compares numerically, ignoring a suffix', () => {
    expect([atLeast('0.10.0', '0.10.0'), atLeast('0.12.0-dev', '0.10.0'), atLeast('1.0.0', '0.10.0')]).toEqual([
      true,
      true,
      true,
    ]);
    expect([atLeast('0.9.9', '0.10.0'), atLeast('garbage', '0.10.0')]).toEqual([false, false]);
  });
});

describe('Watcher', () => {
  afterEach(() => vi.useRealTimers());

  it('subscribes, then watches every readable root', async () => {
    const api = new FakeApi({ 'roots.list': () => [candidate('/a'), candidate('/b', { error: 'gone' })] });
    const watcher = new Watcher(async () => api.asApi());
    watcher.start();
    await vi.waitFor(() => expect(watcher.connected).toBe(true));
    expect(api.calls.map((c) => [c.method, c.params])).toEqual([
      ['subscribe', { topics: ['instances', 'roots', 'web'] }],
      ['roots.list', {}],
      ['instances.watch', { dir: '/a' }],
    ]);
    api.emit('instances.snapshot', snapshot('/a'));
    expect(watcher.view().instances.map((i) => i.name)).toEqual(['web-1']);
    await watcher.stop();
  });

  it('unwatches a root that left the listing', async () => {
    let roots = [candidate('/a'), candidate('/b')];
    const api = new FakeApi({ 'roots.list': () => roots });
    const watcher = new Watcher(async () => api.asApi());
    watcher.start();
    await vi.waitFor(() => expect(watcher.connected).toBe(true));
    roots = [candidate('/a')];
    api.emit('roots.changed', {});
    await vi.waitFor(() => expect(api.calls.at(-1)).toEqual({ method: 'instances.unwatch', params: { dir: '/b' } }));
    await watcher.stop();
  });

  it('reconnects and watches again after the daemon hangs up', async () => {
    vi.useFakeTimers();
    const apis: FakeApi[] = [];
    const watcher = new Watcher(async () => {
      const api = new FakeApi({ 'roots.list': () => [candidate('/a')] });
      apis.push(api);
      return api.asApi();
    });
    watcher.start();
    await vi.waitFor(() => expect(watcher.connected).toBe(true));
    await apis[0].close();
    expect([watcher.connected, watcher.error]).toEqual([false, 'the daemon closed the connection']);
    await vi.advanceTimersByTimeAsync(500);
    await vi.waitFor(() => expect(watcher.connected).toBe(true));
    expect(apis[1].calls.some((c) => c.method === 'instances.watch')).toBe(true);
    await watcher.stop();
  });

  it('retries when the daemon can\'t be reached', async () => {
    vi.useFakeTimers();
    let attempts = 0;
    const watcher = new Watcher(async () => {
      attempts++;
      throw new Error('no daemon');
    });
    watcher.start();
    await vi.waitFor(() => expect(watcher.error).toBe('no daemon'));
    await vi.advanceTimersByTimeAsync(500);
    expect(attempts).toBe(2);
    await watcher.stop();
  });
});
