import { describe, expect, it } from 'vitest';
import { COMMAND, hostRow, OFF, ON, row } from '../shared/fixtures.ts';
import type { Job, State } from '../shared/wire.ts';
import { group, plain, rootLabel, usage } from './view.ts';

const job = (instance: string, state: Job['state']): Job => ({
  id: 1,
  verb: 'stop',
  instance,
  root: '/cfg',
  state,
  phase: null,
  exit: null,
  error: null,
  started: 0,
  ended: null,
});

function state(extra: Partial<State> = {}): State {
  return {
    daemon: { connected: true, error: null },
    roots: [{ root: '/cfg', sandboxes: ['web', 'api'], error: null, snapshotError: null }],
    instances: [],
    jobs: [],
    sessions: {},
    hostTerminals: OFF,
    ...extra,
  };
}

describe('group', () => {
  it('lists every sandbox of a root, sorted, even without instances', () => {
    const [root] = group(state({ instances: [row('web-1')] }));
    expect(root.sandboxes.map((s) => [s.name, s.instances.map((i) => i.name)])).toEqual([
      ['api', []],
      ['web', ['web-1']],
    ]);
  });

  it('adds roots and sandboxes only the instances name', () => {
    const roots = group(state({ instances: [row('x', { root: '/other', sandbox: 'gone' })] }));
    expect(roots.map((r) => r.root)).toEqual(['/cfg', '/other']);
    expect(roots[1].sandboxes[0].name).toBe('gone');
  });

  it('opens a terminal on the host only with the permission, and says how to get it without', () => {
    const shown = (hostTerminals: State['hostTerminals']) =>
      group(state({ instances: [hostRow('app'), hostRow('bare', { os_sandbox: false }), row('web-1')], hostTerminals }))[0].sandboxes[1].instances;
    expect(shown(OFF).map((i) => [i.name, i.terminal, i.noTerminal?.command])).toEqual([
      ['app', false, COMMAND],
      ['bare', false, null],
      ['web-1', true, undefined],
    ]);
    expect(shown(ON).map((i) => [i.name, i.terminal, i.noTerminal === null])).toEqual([
      ['app', true, true],
      ['bare', false, false],
      ['web-1', true, true],
    ]);
  });

  it('attaches the running job, not a finished one', () => {
    const running = group(state({ instances: [row('web-1')], jobs: [job('web-1', 'running')] }));
    expect(running[0].sandboxes[1].instances[0].running?.state).toBe('running');
    const done = group(state({ instances: [row('web-1')], jobs: [job('web-1', 'done')] }));
    expect(done[0].sandboxes[1].instances[0].running).toBeNull();
  });
});

describe('usage', () => {
  it('reads docker stats: a share of one core, memory against its limit', () => {
    expect(usage({ cpu: '1.20%', mem: '512MiB / 2GiB' })).toEqual({
      cpu: { label: '1.2%', detail: '1.20%', ratio: 0.012 },
      mem: { label: '512MiB', detail: '512MiB / 2GiB', ratio: 0.25 },
    });
  });

  it('caps a multi-core cpu share at full', () => {
    expect(usage({ cpu: '250.4%', mem: null }).cpu).toEqual({ label: '250%', detail: '250.4%', ratio: 1 });
  });

  it('reads podman SI units', () => {
    expect(usage({ cpu: null, mem: '500MB / 2GB' }).mem?.ratio).toBe(0.25);
  });

  it('shows memory without a limit as a label only, and no cpu for apple container', () => {
    expect(usage({ cpu: '-', mem: '50.0MiB' })).toEqual({ cpu: null, mem: { label: '50.0MiB', detail: '50.0MiB', ratio: null } });
  });

  it('keeps text it cannot parse as a label', () => {
    expect(usage({ cpu: 'n/a', mem: '--' })).toEqual({ cpu: { label: 'n/a', detail: 'n/a', ratio: null }, mem: null });
  });

  it('only gauges running instances', () => {
    const stopped = row('x', { status: { state: 'exited', text: 'Exited' }, cpu: '5%', mem: '1MiB / 2MiB' });
    const [root] = group(state({ instances: [stopped, row('y', { cpu: '5%', mem: '1MiB / 2MiB' })] }));
    expect(root.sandboxes[1].instances.map((i) => [i.cpu?.label ?? null, i.mem?.ratio ?? null])).toEqual([
      [null, null],
      ['5.0%', 0.5],
    ]);
  });
});

describe('rootLabel', () => {
  it('names a root by its last directory, its parent kept apart', () => {
    expect(rootLabel('/Users/sam/Projects/web')).toEqual({ name: 'web', parent: '/Users/sam/Projects/' });
    expect(rootLabel('/Users/sam/Projects/web/')).toEqual({ name: 'web', parent: '/Users/sam/Projects/' });
  });

  it('keeps a root with no directory to cut whole', () => {
    expect(rootLabel('unknown config')).toEqual({ name: 'unknown config', parent: '' });
    expect(rootLabel('/')).toEqual({ name: '/', parent: '' });
  });
});

describe('plain', () => {
  it('drops terminal escapes and carriage returns before newlines', () => {
    expect(plain('\x1b[1;32mok\x1b[0m\r\nnext')).toBe('ok\nnext');
  });
});
