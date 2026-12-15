// What the server and the page exchange: the state over `/api/events`, the requests the API
// accepts, and the door's answers (`/api/me`, `/api/pair`, `/api/pair/wait`).

import type { InstanceRow } from 'devsandboxes';

export const VERBS = ['start', 'stop', 'rebuild'] as const;
export type Verb = (typeof VERBS)[number];

export interface RootState {
  root: string;
  /** Sandbox names from `roots.list`. */
  sandboxes: string[];
  /** Why the root's config can't be read, or why it can't be watched. */
  error: string | null;
  /** The last snapshot's collection problem (e.g. the runtime is down). */
  snapshotError: string | null;
}

export type JobState = 'running' | 'done' | 'failed';

export interface Job {
  id: number;
  verb: Verb;
  instance: string;
  root: string;
  state: JobState;
  /** The verb's last `progress` phase. */
  phase: string | null;
  exit: number | null;
  error: string | null;
  started: number;
  ended: number | null;
}

export interface State {
  daemon: { connected: boolean; error: string | null };
  roots: RootState[];
  /** Every instance the watched roots list, one row per name. */
  instances: InstanceRow[];
  jobs: Job[];
  /** Each running instance's running helper sessions, oldest first; an instance without any is absent. */
  sessions: Record<string, SessionInfo[]>;
}

/** A helper session in an instance (`sessions.list`). */
export interface SessionInfo {
  id: string;
  /** `shell` or `zidane` when the page started it, `other` for anything else (a CLI `exec`). */
  program: TerminalProgram | 'other';
  /** The command, space-joined, as `session ls` renders it. */
  command: string;
  /** RFC 3339, UTC. */
  started: string;
}

/** `event: output`: a chunk of a job's output. */
export interface JobOutput {
  job: number;
  data: string;
}

/** What a terminal runs: the instance's login shell, or zidane's TUI. */
export const TERMINAL_PROGRAMS = ['shell', 'zidane'] as const;
export type TerminalProgram = (typeof TERMINAL_PROGRAMS)[number];

/** Page → server on `/api/terminal`, one JSON text frame each; the server sends the PTY's output as text frames. */
export type TerminalMessage = { type: 'input'; data: string } | { type: 'resize'; cols: number; rows: number };

/** `POST /api/sessions/end`: end a terminal's helper session in the container. */
export interface EndSessionRequest {
  instance: string;
  session: string;
}

/** `GET /api/me` (200): the paired device this browser's cookie belongs to. */
export interface Me {
  /** The daemon's device id, `D-…`. */
  device: string;
}

/** `GET /api/me` (401): this browser isn't a paired device here. */
export interface Unpaired {
  paired: false;
  /** It sent a device cookie the daemon doesn't know (revoked, or this address and port never paired it). */
  stale: boolean;
}

/** `POST /api/pair`: a pairing request opened for this browser; its id and secret travel in the `devsandbox_pair` cookie only. */
export interface PairOpened {
  /** 6 digits, typed on the computer running devsandbox to approve this browser. */
  code: string;
  /** The device's name, from its User-Agent. */
  name: string;
}

/** `POST /api/pair/wait`: where the request stands; `approved` has set the device cookie, `pending`: ask again, `expired`/`unknown`: open a new one. */
export interface PairWaited {
  state: 'approved' | 'denied' | 'expired' | 'pending' | 'unknown';
}

/** `POST /api/pair` or `/api/pair/wait` (429): too many requests for now. */
export interface PairBusy {
  error: string;
  /** Seconds to wait before trying again, when known. */
  retryAfter: number | null;
}

/** `GET /api/address`: the plain address a phone on this network opens, or `null` with no network address. */
export interface Address {
  url: string | null;
}

export interface ActionRequest {
  verb: Verb;
  instance: string;
}
