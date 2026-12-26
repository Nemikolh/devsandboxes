import { describe, expect, it } from 'vitest';
import { row } from './fixtures.ts';
import { actions, status, terminalReady } from './status.ts';

describe('status and actions', () => {
  it('offers what each container state can take', () => {
    expect([status(row('a')).label, actions(row('a'))]).toEqual(['running', ['stop', 'rebuild']]);
    const stopped = row('a', { status: { state: 'exited', text: 'Exited (0)' } });
    expect([status(stopped).label, actions(stopped)]).toEqual(['stopped', ['start', 'rebuild']]);
    const missing = row('a', { status: { state: 'missing' } });
    expect([status(missing).label, actions(missing)]).toEqual(['no container', ['rebuild']]);
    const unknown = row('a', { status: { state: 'unknown' } });
    expect([status(unknown).label, actions(unknown)]).toEqual(['checking', []]);
  });

  it('offers nothing on an instance that runs on the host', () => {
    const host = row('a', { container: null, runtime: null, status: { state: 'host' } });
    expect([status(host).label, actions(host), terminalReady(host)]).toEqual(['host', [], false]);
    const gone = row('a', { container: null, runtime: null, status: { state: 'missing' } });
    expect([status(gone).label, actions(gone)]).toEqual(['folder gone', []]);
    const failed = row('a', { container: null, runtime: null, phase: { state: 'failed', step: 'x', error: 'y' } });
    expect(actions(failed)).toEqual([]);
  });

  it('lets a phase win over the container status', () => {
    const building = row('a', { phase: { state: 'in-flight', step: 'building' } });
    expect([status(building), actions(building)]).toEqual([{ label: 'building', tone: 'busy', detail: null }, []]);
    const failed = row('a', { phase: { state: 'failed', step: 'postCreateCommand', error: 'exit 1' } });
    expect([status(failed), actions(failed)]).toEqual([
      { label: 'failed', tone: 'bad', detail: 'postCreateCommand: exit 1' },
      ['rebuild'],
    ]);
  });
});
