// What the server and the page exchange: the state over `/api/events`, the requests the API
// accepts, and the door's answers (`/api/me`, `/api/pair`, `/api/pair/wait`).

import type { InstanceRow } from 'devsandboxes';

export const VERBS = ['start', 'stop', 'rebuild'] as const;
export type Verb = (typeof VERBS)[number];

export interface RootState {
  root: string;
  sandboxes: string[];
  error: string | null;
  snapshotError: string | null;
}

export type JobState = 'running' | 'done' | 'failed';

export interface Job {
  id: number;
  verb: Verb;
  instance: string;
  root: string;
  state: JobState;
  phase: string | null;
  exit: number | null;
  error: string | null;
  started: number;
  ended: number | null;
}

export interface State {
  daemon: { connected: boolean; error: string | null };
  roots: RootState[];
  instances: InstanceRow[];
  jobs: Job[];
  sessions: Record<string, SessionInfo[]>;
  hostTerminals: HostTerminals;
}

export interface HostTerminals {
  allowed: boolean;
  command: string;
}

export interface SessionInfo {
  id: string;
  program: TerminalProgram | 'other';
  command: string;
  started: string;
}

export interface JobOutput {
  job: number;
  data: string;
}

export const TERMINAL_PROGRAMS = ['shell', 'zidane'] as const;
export type TerminalProgram = (typeof TERMINAL_PROGRAMS)[number];

export type TerminalMessage = { type: 'input'; data: string } | { type: 'resize'; cols: number; rows: number };

export interface EndSessionRequest {
  instance: string;
  session: string;
}

export interface Me {
  device: string;
}

export interface Unpaired {
  paired: false;
  stale: boolean;
}

export interface PairOpened {
  code: string;
  name: string;
}

export interface PairWaited {
  state: 'approved' | 'denied' | 'expired' | 'pending' | 'unknown';
}

export interface PairBusy {
  error: string;
  retryAfter: number | null;
}

export interface Address {
  url: string | null;
}

export interface ActionRequest {
  verb: Verb;
  instance: string;
}
