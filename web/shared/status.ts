// How an instance row reads and which verbs it offers; the server enforces the same list.

import type { InstanceRow } from 'devsandboxes';
import type { HostTerminals, Verb } from './wire.ts';

export type Tone = 'ok' | 'off' | 'busy' | 'bad' | 'unknown';

export interface Status {
  label: string;
  tone: Tone;
  detail: string | null;
}

export function status(row: InstanceRow): Status {
  if (row.phase?.state === 'in-flight') return { label: row.phase.step, tone: 'busy', detail: null };
  if (row.phase?.state === 'failed') return { label: 'failed', tone: 'bad', detail: `${row.phase.step}: ${row.phase.error}` };
  switch (row.status.state) {
    case 'running':
      return { label: 'running', tone: 'ok', detail: row.status.text };
    case 'exited':
      return { label: 'stopped', tone: 'off', detail: row.status.text };
    case 'host':
      return { label: 'host', tone: 'ok', detail: 'on this host, without a container' };
    case 'missing':
      return { label: row.container === null ? 'folder gone' : 'no container', tone: 'bad', detail: null };
    case 'unknown':
      return { label: 'checking', tone: 'unknown', detail: null };
  }
}

export interface NoTerminal {
  why: string;
  command: string | null;
}

export function terminalReady(row: InstanceRow, onHost: HostTerminals): boolean {
  if (row.phase !== undefined) return false;
  if (row.container !== null) return row.status.state === 'running';
  return onHost.allowed && row.os_sandbox === true && row.status.state === 'host';
}

export function noTerminal(row: InstanceRow, onHost: HostTerminals): NoTerminal | null {
  if (row.container !== null || row.status.state !== 'host') return null;
  if (row.os_sandbox !== true) {
    return { why: "No terminals from a browser here: `os-sandbox = false` leaves it without the OS's sandbox.", command: null };
  }
  if (onHost.allowed) return null;
  return { why: 'Terminals on this host are off for this browser. To allow them, run on the host:', command: onHost.command };
}

export function actions(row: InstanceRow): Verb[] {
  if (row.container === null) return [];
  if (row.phase?.state === 'in-flight') return [];
  if (row.phase?.state === 'failed') return ['rebuild'];
  switch (row.status.state) {
    case 'running':
      return ['stop', 'rebuild'];
    case 'exited':
      return ['start', 'rebuild'];
    case 'missing':
      return ['rebuild'];
    case 'host':
    case 'unknown':
      return [];
  }
}
