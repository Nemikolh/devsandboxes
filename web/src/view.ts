// The state grouped as the page shows it: config root, then sandbox, then instance.

import { actions, noTerminal, status, terminalReady, type NoTerminal, type Status } from '../shared/status.ts';
import type { Job, State, Verb } from '../shared/wire.ts';

export interface InstanceView {
  name: string;
  status: Status;
  drift: boolean;
  actions: Verb[];
  terminal: boolean;
  noTerminal: NoTerminal | null;
  running: Job | null;
  cpu: Gauge | null;
  mem: Gauge | null;
}

export interface Gauge {
  label: string;
  detail: string;
  ratio: number | null;
}

export interface SandboxView {
  name: string;
  instances: InstanceView[];
}

export interface RootView {
  root: string;
  error: string | null;
  snapshotError: string | null;
  sandboxes: SandboxView[];
}

export function group(state: State): RootView[] {
  const running = new Map(state.jobs.filter((j) => j.state === 'running').map((j) => [j.instance, j]));
  const roots = new Map<string, RootView>();
  const root = (dir: string): RootView => {
    let view = roots.get(dir);
    if (!view) roots.set(dir, (view = { root: dir, error: null, snapshotError: null, sandboxes: [] }));
    return view;
  };
  const sandbox = (view: RootView, name: string): SandboxView => {
    let sb = view.sandboxes.find((s) => s.name === name);
    if (!sb) view.sandboxes.push((sb = { name, instances: [] }));
    return sb;
  };

  for (const r of state.roots) {
    const view = root(r.root);
    view.error = r.error;
    view.snapshotError = r.snapshotError;
    for (const name of r.sandboxes) sandbox(view, name);
  }
  for (const row of state.instances) {
    sandbox(root(row.root ?? 'unknown config'), row.sandbox).instances.push({
      name: row.name,
      status: status(row),
      drift: row.drift,
      actions: actions(row),
      terminal: terminalReady(row, state.hostTerminals),
      noTerminal: noTerminal(row, state.hostTerminals),
      running: running.get(row.name) ?? null,
      ...(row.status.state === 'running' ? usage(row) : { cpu: null, mem: null }),
    });
  }
  for (const view of roots.values()) view.sandboxes.sort((a, b) => a.name.localeCompare(b.name));
  return [...roots.values()];
}

export function usage(row: { cpu: string | null; mem: string | null }): { cpu: Gauge | null; mem: Gauge | null } {
  return { cpu: cpuGauge(row.cpu), mem: memGauge(row.mem) };
}

function cpuGauge(text: string | null): Gauge | null {
  const t = text?.trim();
  if (!t || t === '-' || t === '--') return null;
  const m = /^(\d+(?:\.\d+)?)\s*%$/.exec(t);
  if (!m) return { label: t, detail: t, ratio: null };
  const pct = Number(m[1]);
  return { label: `${pct < 10 ? pct.toFixed(1) : Math.round(pct)}%`, detail: t, ratio: Math.min(pct / 100, 1) };
}

function memGauge(text: string | null): Gauge | null {
  const t = text?.trim();
  if (!t || t === '-' || t === '--') return null;
  const [used, limit] = t.split('/').map((s) => s.trim());
  const usedBytes = bytes(used);
  const limitBytes = limit === undefined ? null : bytes(limit);
  return {
    label: used,
    detail: limit === undefined ? used : `${used} / ${limit}`,
    ratio: usedBytes !== null && limitBytes ? Math.min(usedBytes / limitBytes, 1) : null,
  };
}

const UNITS: Record<string, number> = {
  b: 1,
  kb: 1e3,
  kib: 1024,
  mb: 1e6,
  mib: 1024 ** 2,
  gb: 1e9,
  gib: 1024 ** 3,
  tb: 1e12,
  tib: 1024 ** 4,
};

function bytes(text: string): number | null {
  const m = /^(\d+(?:\.\d+)?)\s*([a-z]+)$/i.exec(text);
  const unit = m && UNITS[m[2].toLowerCase()];
  return m && unit ? Number(m[1]) * unit : null;
}

export function rootLabel(root: string): { name: string; parent: string } {
  const trimmed = root.replace(/\/+$/, '');
  const cut = trimmed.lastIndexOf('/');
  if (cut < 0 || trimmed === '') return { name: root, parent: '' };
  return { name: trimmed.slice(cut + 1), parent: trimmed.slice(0, cut + 1) };
}

export function plain(output: string): string {
  return output.replace(/\x1b\[[0-?]*[ -/]*[@-~]/g, '').replace(/\r\n/g, '\n');
}
