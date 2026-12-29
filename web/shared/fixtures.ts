// Test fixtures: an `InstanceRow` as the daemon lists a running instance, and one on the host.

import type { InstanceRow } from 'devsandboxes';
import type { HostTerminals } from './wire.ts';

export const COMMAND = 'devsandbox web set D-1 --host-terminals on';
export const OFF: HostTerminals = { allowed: false, command: COMMAND };
export const ON: HostTerminals = { allowed: true, command: COMMAND };

export function hostRow(name: string, extra: Partial<InstanceRow> = {}): InstanceRow {
  return row(name, { container: null, runtime: null, os_sandbox: true, status: { state: 'host' }, ...extra });
}

export function row(name: string, extra: Partial<InstanceRow> = {}): InstanceRow {
  return {
    name,
    sandbox: 'web',
    container: `devsandbox-${name}`,
    status: { state: 'running', text: 'Up 2 minutes' },
    uptime_secs: 120,
    cpu: null,
    mem: null,
    folder: '/w',
    worktree: false,
    services: [],
    workspace: '/w',
    remote_user: null,
    remote_env_len: 0,
    base_folder: '/w',
    drift: false,
    done: false,
    profile_disallowed: false,
    browser_sandbox: null,
    github_repos: [],
    build_notes: [],
    root: '/cfg',
    ...extra,
  };
}
