// Each running instance's helper sessions, from the daemon's `sessions.list` every few seconds, so
// the page shows what runs in the container (sessions other browsers or the CLI started too), not
// only the tabs it has open. An instance whose listing fails keeps its last sessions. `session ls`'s
// attached column isn't kept: a client a runtime left behind stays "attached" until the next
// attach displaces it.

import { EventEmitter } from 'node:events';
import type { InstanceRow } from 'devsandboxes';
import { terminalReady } from '../shared/status.ts';
import type { SessionInfo } from '../shared/wire.ts';
import { LOGIN_SHELL, TERMINAL_ENV } from './terminal.ts';

export const SESSIONS_POLL_MS = 3000;

export interface SessionTarget {
  root: string;
  name: string;
}

export type ListSessions = (targets: SessionTarget[]) => Promise<Record<string, string[] | null>>;

export class Sessions extends EventEmitter<{ change: [] }> {
  readonly #rows: () => InstanceRow[];
  readonly #list: ListSessions;
  #view: Record<string, SessionInfo[]> = {};
  #inFlight: Promise<void> | null = null;
  #again = false;
  #timer: NodeJS.Timeout | null = null;

  constructor(rows: () => InstanceRow[], list: ListSessions) {
    super();
    this.#rows = rows;
    this.#list = list;
  }

  view(): Record<string, SessionInfo[]> {
    return this.#view;
  }

  start(): void {
    void this.refresh();
    this.#timer = setInterval(() => void this.refresh(), SESSIONS_POLL_MS);
  }

  stop(): void {
    if (this.#timer) clearInterval(this.#timer);
  }

  refresh(): Promise<void> {
    if (this.#inFlight) {
      this.#again = true;
      return this.#inFlight;
    }
    this.#inFlight = this.#poll().finally(() => {
      this.#inFlight = null;
      if (this.#again) {
        this.#again = false;
        void this.refresh();
      }
    });
    return this.#inFlight;
  }

  async #poll(): Promise<void> {
    const targets = this.#rows()
      .filter((r) => r.root !== null && terminalReady(r))
      .map((r) => ({ root: r.root as string, name: r.name }));
    let lines: Record<string, string[] | null>;
    try {
      lines = targets.length === 0 ? {} : await this.#list(targets);
    } catch {
      return;
    }
    const next: Record<string, SessionInfo[]> = {};
    for (const { name } of targets) {
      const listed = lines[name];
      const sessions = listed === undefined || listed === null ? this.#view[name] : running(listed);
      if (sessions?.length) next[name] = sessions;
    }
    if (JSON.stringify(next) === JSON.stringify(this.#view)) return;
    this.#view = next;
    this.emit('change');
  }
}

const LINE = /^(\d{10}-[0-9a-f]{4}) (running|lost|exited -?\d+|killed \d+) (?:attached|detached|-) (\S+)(?: (.*))?$/;
const OURS = `${['env', ...TERMINAL_ENV].join(' ')} `;
const SHELL = `${LOGIN_SHELL.slice(0, 2).join(' ')} ${LOGIN_SHELL[2]}`.slice(0, 24);

export function running(lines: string[]): SessionInfo[] {
  const out: SessionInfo[] = [];
  for (const line of lines) {
    const m = LINE.exec(line);
    if (!m || m[2] !== 'running') continue;
    const command = m[4] ?? '';
    out.push({ id: m[1], started: m[3], command, program: programOf(command) });
  }
  return out;
}

export function programOf(command: string): SessionInfo['program'] {
  if (!command.startsWith(OURS)) return 'other';
  const rest = command.slice(OURS.length);
  if (rest === 'zidane') return 'zidane';
  if (rest.startsWith(SHELL)) return 'shell';
  return 'other';
}
