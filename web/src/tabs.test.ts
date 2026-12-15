import { describe, expect, it } from 'vitest';
import { closeTab, groups, labelOf, loadTabs, openTab, replaceSession, saveTabs, tabFor, type Tab } from './tabs.ts';

const memory = () => {
  const items = new Map<string, string>();
  return { getItem: (k: string) => items.get(k) ?? null, setItem: (k: string, v: string) => void items.set(k, v) };
};

const S = (n: number) => `17973219${String(n).padStart(2, '0')}-0001`;
const tab = (instance: string, program: Tab['program'], n: number): Tab => ({ instance, program, session: S(n) });
const open = (...tabs: Tab[]) => tabs.reduce(openTab, [] as Tab[]);

describe('tabs', () => {
  it('keeps an instance’s tabs together, and opens a session once', () => {
    const t = open(tab('a', 'shell', 1), tab('b', 'shell', 2), tab('a', 'zidane', 3));
    expect(t.map((x) => x.session)).toEqual([S(1), S(3), S(2)]);
    expect(openTab(t, tab('a', 'shell', 1))).toBe(t);
  });

  it('finds the tab an instance has for a program', () => {
    const t = open(tab('a', 'shell', 1), tab('a', 'zidane', 2));
    expect(tabFor(t, 'a', 'zidane')?.session).toBe(S(2));
    expect(tabFor(t, 'b', 'shell')).toBeUndefined();
  });

  it('shows the next tab after a close, else the previous, else none', () => {
    const t = open(tab('a', 'shell', 1), tab('a', 'shell', 2), tab('a', 'shell', 3));
    expect(closeTab(t, S(2)).next?.session).toBe(S(3));
    expect(closeTab(t, S(3)).next?.session).toBe(S(2));
    expect(closeTab([t[0]], S(1))).toEqual({ tabs: [], next: null });
    expect(closeTab(t, S(9))).toEqual({ tabs: t, next: null });
  });

  it('swaps a tab’s session in place', () => {
    const t = open(tab('a', 'shell', 1), tab('b', 'shell', 2));
    expect(replaceSession(t, S(1), S(5))).toEqual([tab('a', 'shell', 5), tab('b', 'shell', 2)]);
  });

  it('groups by instance and numbers a program’s repeat tabs', () => {
    const t = open(tab('a', 'shell', 1), tab('b', 'zidane', 2), tab('a', 'zidane', 3), tab('a', 'shell', 4));
    expect(groups(t).map((g) => [g.instance, g.tabs.map((x) => x.label)])).toEqual([
      ['a', ['shell', 'zidane', 'shell 2']],
      ['b', ['zidane']],
    ]);
    expect(labelOf(t, S(4))).toBe('shell 2');
    expect(labelOf(t, S(9))).toBeNull();
  });

  it('round-trips through storage, dropping what it can’t trust', () => {
    const store = memory();
    const t = open(tab('a', 'shell', 1));
    saveTabs(store, t);
    expect(loadTabs(store)).toEqual(t);
    store.setItem(
      'devsandbox-web:tabs',
      JSON.stringify({
        tabs: [tab('a', 'shell', 1), tab('a', 'shell', 1), { instance: 'a', program: 'vim', session: S(2) }, { instance: 'a', program: 'shell', session: '../x' }],
      }),
    );
    expect(loadTabs(store)).toEqual([tab('a', 'shell', 1)]);
    store.setItem('devsandbox-web:tabs', '{');
    expect(loadTabs(store)).toEqual([]);
  });
});
