// A scripted stand-in for the npm client's `Api`, for tests: answers calls from `answers`,
// records them, and emits notifications on demand.

import { EventEmitter } from 'node:events';
import type { Api, InstanceRow } from 'devsandboxes';

export type Answer = (params: unknown) => unknown;

export class FakeApi extends EventEmitter {
  calls: Array<{ method: string; params: unknown }> = [];
  closed = false;
  daemon = { version: '0.12.0', build: 0, protocol: 1 };
  answers: Record<string, Answer>;

  constructor(answers: Record<string, Answer> = {}) {
    super();
    this.answers = answers;
  }

  async call(method: string, params?: unknown): Promise<unknown> {
    this.calls.push({ method, params });
    const answer = this.answers[method];
    return answer ? answer(params) : { ok: true };
  }

  async subscribe(topics: readonly string[]): Promise<void> {
    await this.call('subscribe', { topics: [...topics] });
  }

  async close(): Promise<void> {
    if (this.closed) return;
    this.closed = true;
    this.emit('close', { code: 0, signal: null });
  }

  asApi(): Api {
    return this as unknown as Api;
  }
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
