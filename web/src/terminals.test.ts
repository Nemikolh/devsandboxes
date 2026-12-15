import { describe, expect, it } from 'vitest';
import type { Tab } from './tabs.ts';
import { linkTone, Terminals, type Link, type Live } from './terminals.ts';

class FakeLive implements Live {
  link: Link = { state: 'idle' };
  disposed = false;
  #listeners = new Set<() => void>();
  readonly tab: Tab;
  constructor(tab: Tab) {
    this.tab = tab;
  }
  subscribe(l: () => void) {
    this.#listeners.add(l);
    return () => this.#listeners.delete(l);
  }
  set(link: Link) {
    this.link = link;
    for (const l of this.#listeners) l();
  }
  dispose() {
    this.disposed = true;
  }
}

const tab = (session: string): Tab => ({ instance: 'a', program: 'shell', session });

describe('Terminals', () => {
  it('makes one live terminal per session and keeps it across views', () => {
    const made: string[] = [];
    const t = new Terminals((x) => (made.push(x.session), new FakeLive(x)));
    const first = t.get(tab('1797262784-0001'));
    expect(t.get(tab('1797262784-0001'))).toBe(first);
    expect(made).toEqual(['1797262784-0001']);
  });

  it('tells every link change but not a creation (its link is idle, as none), and disposes what closes or is no longer a tab', () => {
    const t = new Terminals((x) => new FakeLive(x));
    let changes = 0;
    t.subscribe(() => changes++);
    const a = t.get(tab('1797262784-0001'));
    const b = t.get(tab('1797262784-0002'));
    a.set({ state: 'open' });
    expect(t.links()).toEqual({ '1797262784-0001': { state: 'open' }, '1797262784-0002': { state: 'idle' } });
    expect(changes).toBe(1);
    t.retain(new Set(['1797262784-0002']));
    expect([a.disposed, b.disposed]).toEqual([true, false]);
    a.set({ state: 'connecting' });
    expect(changes).toBe(2);
    t.close('1797262784-0002');
    expect(b.disposed).toBe(true);
    expect(t.links()).toEqual({});
  });

  it('colours a link by how it stands', () => {
    expect([undefined, { state: 'idle' }, { state: 'connecting' }, { state: 'open' }].map((l) => linkTone(l as Link))).toEqual(['off', 'off', 'busy', 'ok']);
    expect(linkTone({ state: 'ended', why: 'exit 0', exited: true })).toBe('off');
    expect(linkTone({ state: 'ended', why: 'refused', exited: false })).toBe('bad');
  });
});
