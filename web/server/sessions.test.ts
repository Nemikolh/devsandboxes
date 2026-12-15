import { describe, expect, it } from 'vitest';
import type { InstanceRow } from 'devsandboxes';
import { row } from './fake.ts';
import { programOf, running, Sessions, type ListSessions } from './sessions.ts';

const SHELL_ARGV =
  'env TERM=xterm-256color COLORTERM=truecolor sh -lc command -v zsh >/dev/null 2>&1 && exec zsh -l; command -v bash >/dev/null 2>&1 && exec bash -l; exec sh -l';
const ZIDANE_ARGV = 'env TERM=xterm-256color COLORTERM=truecolor zidane';

describe('running', () => {
  it('keeps running sessions, oldest first, with what started them', () => {
    expect(
      running([
        `1797321982-0921 running attached 2026-12-15T08:06:22Z ${SHELL_ARGV}`,
        '1797321990-0001 exited 0 - 2026-12-15T08:06:30Z bash',
        '1797321991-0002 killed 9 - 2026-12-15T08:06:31Z bash',
        '1797321992-0003 lost - 2026-12-15T08:06:32Z bash',
        `1797324255-2357 running detached 2026-12-15T08:44:15Z ${ZIDANE_ARGV}`,
        '1797324256-2358 running detached 2026-12-15T08:44:16Z',
        'garbage',
      ]),
    ).toEqual([
      { id: '1797321982-0921', started: '2026-12-15T08:06:22Z', command: SHELL_ARGV, program: 'shell' },
      { id: '1797324255-2357', started: '2026-12-15T08:44:15Z', command: ZIDANE_ARGV, program: 'zidane' },
      { id: '1797324256-2358', started: '2026-12-15T08:44:16Z', command: '', program: 'other' },
    ]);
  });
});

describe('programOf', () => {
  it("names only what the page starts, even cut short by session ls", () => {
    expect(programOf(SHELL_ARGV.slice(0, 100) + '…')).toBe('shell');
    expect(programOf(ZIDANE_ARGV)).toBe('zidane');
    expect(programOf('zidane')).toBe('other');
    expect(programOf(`${ZIDANE_ARGV} --resume`)).toBe('other');
    expect(programOf('bash -l')).toBe('other');
  });
});

describe('Sessions', () => {
  const line = (id: string) => `${id} running detached 2026-12-15T08:06:22Z ${ZIDANE_ARGV}`;

  function setup(rows: InstanceRow[], answers: Array<Record<string, string[] | null>>) {
    const asked: string[][] = [];
    const list: ListSessions = async (targets) => {
      asked.push(targets.map((t) => t.name));
      return answers.shift() ?? {};
    };
    const sessions = new Sessions(() => rows, list);
    let changes = 0;
    sessions.on('change', () => changes++);
    return { sessions, asked, changes: () => changes };
  }

  it('lists only running instances with a root, and tells a change once', async () => {
    const rows = [row('a'), row('b', { status: { state: 'exited', text: 'Exited' } }), row('c', { root: null })];
    const { sessions, asked, changes } = setup(rows, [{ a: [line('1797321982-0921')] }, { a: [line('1797321982-0921')] }]);
    await sessions.refresh();
    await sessions.refresh();
    expect(asked).toEqual([['a'], ['a']]);
    expect(Object.keys(sessions.view())).toEqual(['a']);
    expect(changes()).toBe(1);
  });

  it('keeps the last sessions of an instance whose listing failed, and drops a stopped one', async () => {
    const rows = [row('a'), row('b')];
    const { sessions } = setup(rows, [{ a: [line('1797321982-0921')], b: [line('1797321982-0922')] }, { a: null, b: [] }]);
    await sessions.refresh();
    await sessions.refresh();
    expect(Object.keys(sessions.view())).toEqual(['a']);
    rows.splice(0, 1, row('a', { status: { state: 'exited', text: 'Exited' } }));
    await sessions.refresh();
    expect(sessions.view()).toEqual({});
  });

  it('runs a refresh asked for mid-poll once the poll ends', async () => {
    const { sessions, asked } = setup([row('a')], [{}, {}, {}]);
    const first = sessions.refresh();
    expect(sessions.refresh()).toBe(first);
    expect(sessions.refresh()).toBe(first);
    await first;
    await new Promise((r) => setTimeout(r, 10));
    expect(asked.length).toBe(2);
  });
});
