import { describe, expect, it } from 'vitest';
import { row } from '../server/fake.ts';
import { actions, status } from './status.ts';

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
