// Verbs started from the page. Each gets its own daemon connection, so every `output` and
// `progress` on it is that verb's, and it runs to its end whoever watches. The daemon runs a
// verb with the request's `env` as its whole environment: the server's own is passed. A rebuild
// is sent with `force`: without it one with no config drift does nothing, and the button recreates.

import { EventEmitter } from 'node:events';
import type { Api } from 'devsandboxes';
import type { Job, JobOutput, Verb } from '../shared/wire.ts';
import { message, type Connect } from './daemon.ts';

const KEEP_JOBS = 50;
const OUTPUT_CAP = 256 * 1024;

export class Busy extends Error {}

export class Jobs extends EventEmitter<{ change: []; output: [JobOutput] }> {
  readonly #connect: Connect;
  readonly #env: Record<string, string>;
  #next = 1;
  #jobs = new Map<number, Job>();
  #outputs = new Map<number, string>();

  constructor(connect: Connect, env: Record<string, string>) {
    super();
    this.#connect = connect;
    this.#env = env;
  }

  list(): Job[] {
    return [...this.#jobs.values()];
  }

  output(id: number): string {
    return this.#outputs.get(id) ?? '';
  }

  start(verb: Verb, instance: string, root: string): Job {
    const running = this.list().find((j) => j.instance === instance && j.state === 'running');
    if (running) throw new Busy(`${instance}: a ${running.verb} is already running`);
    const job: Job = {
      id: this.#next++,
      verb,
      instance,
      root,
      state: 'running',
      phase: null,
      exit: null,
      error: null,
      started: Date.now(),
      ended: null,
    };
    this.#jobs.set(job.id, job);
    this.#outputs.set(job.id, '');
    this.#trim();
    this.emit('change');
    void this.#run(job);
    return job;
  }

  async #run(job: Job): Promise<void> {
    let api: Api | null = null;
    try {
      api = await this.#connect();
      api.on('output', (o) => this.#append(job.id, o.data));
      api.on('progress', (p) => {
        job.phase = p.phase;
        this.emit('change');
      });
      const target = { root: job.root, env: this.#env, instance: job.instance };
      await (job.verb === 'rebuild' ? api.call('rebuild', { ...target, force: true }) : api.call(job.verb, target));
      job.state = 'done';
      job.exit = 0;
    } catch (e) {
      job.state = 'failed';
      job.error = message(e);
      job.exit = exitOf(e);
    } finally {
      job.ended = Date.now();
      this.emit('change');
      await api?.close().catch(() => {});
    }
  }

  #append(id: number, data: string): void {
    const all = (this.#outputs.get(id) ?? '') + data;
    this.#outputs.set(id, all.length > OUTPUT_CAP ? all.slice(-OUTPUT_CAP) : all);
    this.emit('output', { job: id, data });
  }

  #trim(): void {
    for (const job of this.list()) {
      if (this.#jobs.size <= KEEP_JOBS) return;
      if (job.state === 'running') continue;
      this.#jobs.delete(job.id);
      this.#outputs.delete(job.id);
    }
  }
}

function exitOf(e: unknown): number | null {
  const exit = (e as { data?: { exit?: unknown } } | null)?.data?.exit;
  return typeof exit === 'number' ? exit : null;
}
