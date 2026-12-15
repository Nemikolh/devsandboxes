// One live terminal per open tab, held outside the component tree: its xterm.js and WebSocket outlive
// the route that shows it, so switching tabs keeps the connection and the scrollback, and only the
// shown terminal is in the page. A view attaches a terminal's element and detaches it on leaving;
// closing the tab disposes it (the session runs on in the container).

import type { Tab } from './tabs.ts';

export type Link =
  | { state: 'idle' }
  | { state: 'connecting' }
  | { state: 'open' }
  | { state: 'ended'; why: string; exited: boolean };

export interface Live {
  readonly tab: Tab;
  readonly link: Link;
  subscribe(listener: () => void): () => void;
  dispose(): void;
}

export class Terminals<L extends Live> {
  readonly #create: (tab: Tab) => L;
  readonly #live = new Map<string, { live: L; unsubscribe: () => void }>();
  readonly #listeners = new Set<() => void>();

  constructor(create: (tab: Tab) => L) {
    this.#create = create;
  }

  get(tab: Tab): L {
    const known = this.#live.get(tab.session);
    if (known) return known.live;
    const live = this.#create(tab);
    this.#live.set(tab.session, { live, unsubscribe: live.subscribe(() => this.#changed()) });
    return live;
  }

  links(): Record<string, Link> {
    return Object.fromEntries([...this.#live].map(([session, { live }]) => [session, live.link]));
  }

  close(session: string): void {
    const known = this.#live.get(session);
    if (!known) return;
    this.#live.delete(session);
    known.unsubscribe();
    known.live.dispose();
    this.#changed();
  }

  retain(sessions: ReadonlySet<string>): void {
    for (const session of [...this.#live.keys()]) if (!sessions.has(session)) this.close(session);
  }

  subscribe(listener: () => void): () => void {
    this.#listeners.add(listener);
    return () => this.#listeners.delete(listener);
  }

  #changed(): void {
    for (const l of this.#listeners) l();
  }
}

export function linkTone(link: Link | undefined): string {
  if (!link || link.state === 'idle') return 'off';
  if (link.state === 'connecting') return 'busy';
  if (link.state === 'open') return 'ok';
  return link.exited ? 'off' : 'bad';
}
