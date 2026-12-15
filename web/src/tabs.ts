// The terminal tabs this browser has open, kept in localStorage so a reload reattaches them. Each
// tab names a helper session in an instance; closing a tab only detaches, the session runs on until
// it is ended. Which tab shows is the route's, not this list's. A new tab goes after its instance's
// last one, so an instance's tabs stay together.

import { mintSessionId, SESSION_ID } from '../shared/session.ts';
import { TERMINAL_PROGRAMS, type TerminalProgram } from '../shared/wire.ts';

export interface KeyValue {
  getItem(key: string): string | null;
  setItem(key: string, value: string): void;
}

export interface Tab {
  instance: string;
  program: TerminalProgram;
  session: string;
}

export interface TabGroup {
  instance: string;
  tabs: Array<{ tab: Tab; label: string }>;
}

const KEY = 'devsandbox-web:tabs';

export const mint = () => mintSessionId(Date.now(), Math.random());

export function loadTabs(store: KeyValue): Tab[] {
  let value: unknown;
  try {
    value = JSON.parse(store.getItem(KEY) ?? 'null');
  } catch {
    return [];
  }
  const tabs = typeof value === 'object' && value !== null ? (value as Record<string, unknown>).tabs : null;
  const valid = (Array.isArray(tabs) ? tabs : []).filter(isTab);
  return valid.filter((t, i) => valid.findIndex((u) => u.session === t.session) === i);
}

export function saveTabs(store: KeyValue, tabs: Tab[]): void {
  store.setItem(KEY, JSON.stringify({ tabs }));
}

function isTab(t: unknown): t is Tab {
  if (typeof t !== 'object' || t === null) return false;
  const { instance, program, session } = t as Record<string, unknown>;
  return (
    typeof instance === 'string' &&
    instance !== '' &&
    TERMINAL_PROGRAMS.includes(program as TerminalProgram) &&
    typeof session === 'string' &&
    SESSION_ID.test(session)
  );
}

export function openTab(tabs: Tab[], tab: Tab): Tab[] {
  if (tabs.some((x) => x.session === tab.session)) return tabs;
  const last = tabs.findLastIndex((x) => x.instance === tab.instance);
  const at = last < 0 ? tabs.length : last + 1;
  return [...tabs.slice(0, at), tab, ...tabs.slice(at)];
}

export function tabFor(tabs: Tab[], instance: string, program: TerminalProgram): Tab | undefined {
  return tabs.find((x) => x.instance === instance && x.program === program);
}

export function closeTab(tabs: Tab[], session: string): { tabs: Tab[]; next: Tab | null } {
  const at = tabs.findIndex((x) => x.session === session);
  if (at < 0) return { tabs, next: null };
  const rest = tabs.filter((_, i) => i !== at);
  return { tabs: rest, next: rest[at] ?? rest[at - 1] ?? null };
}

export function replaceSession(tabs: Tab[], session: string, next: string): Tab[] {
  return tabs.map((x) => (x.session === session ? { ...x, session: next } : x));
}

export function groups(tabs: Tab[]): TabGroup[] {
  const out: TabGroup[] = [];
  const counts = new Map<string, number>();
  for (const tab of tabs) {
    let group = out.find((g) => g.instance === tab.instance);
    if (!group) out.push((group = { instance: tab.instance, tabs: [] }));
    const key = `${tab.instance}:${tab.program}`;
    const n = (counts.get(key) ?? 0) + 1;
    counts.set(key, n);
    group.tabs.push({ tab, label: n === 1 ? tab.program : `${tab.program} ${n}` });
  }
  return out;
}

export function labelOf(tabs: Tab[], session: string): string | null {
  for (const g of groups(tabs)) for (const x of g.tabs) if (x.tab.session === session) return x.label;
  return null;
}
