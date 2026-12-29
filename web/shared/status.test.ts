import { describe, expect, it } from 'vitest';
import { COMMAND, hostRow, OFF, ON, row } from './fixtures.ts';
import { actions, noTerminal, status, terminalReady } from './status.ts';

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

  it('offers no action on an instance that runs on the host', () => {
    const host = hostRow('a');
    expect([status(host).label, actions(host)]).toEqual(['host', []]);
    const gone = hostRow('a', { status: { state: 'missing' } });
    expect([status(gone).label, actions(gone), terminalReady(gone, ON), noTerminal(gone, OFF)]).toEqual(['folder gone', [], false, null]);
    const failed = row('a', { container: null, runtime: null, phase: { state: 'failed', step: 'x', error: 'y' } });
    expect(actions(failed)).toEqual([]);
  });

  it("opens a terminal on the host with this browser's permission, in the OS's sandbox only", () => {
    const [sandboxed, bare] = [hostRow('a'), hostRow('a', { os_sandbox: false })];
    expect([terminalReady(sandboxed, ON), noTerminal(sandboxed, ON)]).toEqual([true, null]);
    expect([terminalReady(sandboxed, OFF), noTerminal(sandboxed, OFF)?.command]).toEqual([false, COMMAND]);
    for (const may of [ON, OFF]) {
      expect([terminalReady(bare, may), noTerminal(bare, may)?.command]).toEqual([false, null]);
      expect(noTerminal(bare, may)?.why).toContain('os-sandbox = false');
    }
    expect([terminalReady(row('a'), OFF), noTerminal(row('a'), OFF)]).toEqual([true, null]);
    expect(terminalReady(hostRow('a', { phase: { state: 'in-flight', step: 'preparing' } }), ON)).toBe(false);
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
