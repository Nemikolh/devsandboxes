// One daemon connection that keeps every config root watched: `roots.list` (again on
// `roots.changed`), an `instances.watch` per root, the latest `instances.snapshot` per root kept.
// It also relays `webDevices.changed` as `devices`, and emits `devices` on every (re)connect,
// since changes made while it was away were missed.
// The daemon exits on idle, handoff or shutdown: the relay then closes and this reconnects.

import { EventEmitter } from 'node:events';
import type { Api, InstanceRow, InstancesSnapshot, RootCandidate } from 'devsandboxes';
import type { RootState } from '../shared/wire.ts';

export type Connect = () => Promise<Api>;

const RETRY_MS = [500, 1000, 2000, 5000];

export const MIN_DAEMON_VERSION = '0.10.0';

export function requireDaemon(connect: Connect, min = MIN_DAEMON_VERSION): Connect {
  return async () => {
    const api = await connect();
    const version = api.daemon.version;
    if (!atLeast(version, min)) {
      await api.close().catch(() => {});
      throw new Error(
        `the devsandbox daemon is ${version}, this dashboard needs ${min} or later: ` +
          'point DEVSANDBOX_BINARY at a newer devsandbox, which takes the daemon over',
      );
    }
    return api;
  };
}

export async function using<T>(connect: Connect, f: (api: Api) => Promise<T>): Promise<T> {
  const api = await connect();
  try {
    return await f(api);
  } finally {
    await api.close().catch(() => {});
  }
}

export function atLeast(version: string, min: string): boolean {
  const parse = (v: string) => /^(\d+)\.(\d+)\.(\d+)/.exec(v)?.slice(1).map(Number);
  const [have, want] = [parse(version), parse(min)];
  if (!have || !want) return false;
  for (let i = 0; i < 3; i++) if (have[i] !== want[i]) return have[i] > want[i];
  return true;
}

export interface View {
  roots: RootState[];
  instances: InstanceRow[];
}

export class Watcher extends EventEmitter<{ change: []; devices: [] }> {
  connected = false;
  error: string | null = null;
  readonly #connect: Connect;
  #api: Api | null = null;
  #roots: RootCandidate[] = [];
  #watched = new Set<string>();
  #watchErrors = new Map<string, string>();
  #snapshots = new Map<string, InstancesSnapshot>();
  #attempt = 0;
  #timer: NodeJS.Timeout | null = null;
  #stopped = false;

  constructor(connect: Connect) {
    super();
    this.#connect = connect;
  }

  start(): void {
    void this.#open();
  }

  async stop(): Promise<void> {
    this.#stopped = true;
    if (this.#timer) clearTimeout(this.#timer);
    const api = this.#api;
    this.#api = null;
    await api?.close();
  }

  view(): View {
    return merge(this.#roots, this.#snapshots, this.#watchErrors);
  }

  async #open(): Promise<void> {
    let api: Api | null = null;
    try {
      api = await this.#connect();
      if (this.#stopped) return void (await api.close());
      this.#api = api;
      this.#watched = new Set();
      const self = api;
      api.on('instances.snapshot', (s) => {
        this.#snapshots.set(s.dir, s);
        this.emit('change');
      });
      api.on('roots.changed', () => void this.#refresh(self).catch(() => {}));
      api.on('webDevices.changed', () => this.emit('devices'));
      api.on('close', () => this.#lost(self, 'the daemon closed the connection'));
      await api.subscribe(['instances', 'roots', 'web']);
      await this.#refresh(api);
      this.connected = true;
      this.error = null;
      this.#attempt = 0;
      this.emit('change');
      this.emit('devices');
    } catch (e) {
      if (api) {
        this.#lost(api, message(e));
        await api.close().catch(() => {});
      } else {
        this.#lost(null, message(e));
      }
    }
  }

  async #refresh(api: Api): Promise<void> {
    const roots = await api.call('roots.list', {});
    if (api !== this.#api) return;
    const listed = new Set(roots.map((r) => r.root));
    for (const dir of this.#watched) {
      if (listed.has(dir)) continue;
      this.#watched.delete(dir);
      this.#snapshots.delete(dir);
      await api.call('instances.unwatch', { dir }).catch(() => {});
    }
    for (const r of roots) {
      if (r.error !== null || this.#watched.has(r.root)) continue;
      try {
        await api.call('instances.watch', { dir: r.root });
        this.#watched.add(r.root);
        this.#watchErrors.delete(r.root);
      } catch (e) {
        this.#watchErrors.set(r.root, message(e));
      }
    }
    this.#roots = roots;
    this.emit('change');
  }

  #lost(api: Api | null, why: string): void {
    if (api !== null && api !== this.#api) return;
    this.#api = null;
    this.connected = false;
    this.error = why;
    this.#snapshots.clear();
    this.emit('change');
    if (this.#stopped) return;
    const delay = RETRY_MS[Math.min(this.#attempt++, RETRY_MS.length - 1)];
    this.#timer = setTimeout(() => void this.#open(), delay);
  }
}

export function merge(
  roots: readonly RootCandidate[],
  snapshots: ReadonlyMap<string, InstancesSnapshot>,
  watchErrors: ReadonlyMap<string, string>,
): View {
  const byName = new Map<string, InstanceRow>();
  for (const [dir, snapshot] of snapshots) {
    for (const row of snapshot.instances) {
      if (!byName.has(row.name)) byName.set(row.name, { ...row, root: row.root ?? dir });
    }
  }
  return {
    roots: roots.map((r) => ({
      root: r.root,
      sandboxes: r.sandboxes.map((s) => s.name),
      error: r.error ?? watchErrors.get(r.root) ?? null,
      snapshotError: snapshots.get(r.root)?.error ?? null,
    })),
    instances: [...byName.values()].sort((a, b) => a.name.localeCompare(b.name)),
  };
}

export function message(e: unknown): string {
  return e instanceof Error ? e.message : String(e);
}
