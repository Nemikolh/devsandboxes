import { describe, expect, it, vi } from 'vitest';
import { FakeApi } from './fake.ts';
import { Busy, Jobs } from './jobs.ts';

describe('Jobs', () => {
  it('runs a verb on its own connection with the env, streams its output, then hangs up', async () => {
    const api = new FakeApi({
      stop: () => {
        api.emit('output', { request: 1, stream: 'stderr', data: 'stopping\n' });
        return { instance: 'web-1', exit: 0 };
      },
    });
    const jobs = new Jobs(async () => api.asApi(), { PATH: '/bin' });
    const outputs: string[] = [];
    jobs.on('output', (o) => outputs.push(o.data));
    const job = jobs.start('stop', 'web-1', '/cfg');
    await vi.waitFor(() => expect(jobs.list()[0].state).toBe('done'));
    expect(api.calls).toEqual([{ method: 'stop', params: { root: '/cfg', env: { PATH: '/bin' }, instance: 'web-1' } }]);
    expect([outputs, jobs.output(job.id), api.closed]).toEqual([['stopping\n'], 'stopping\n', true]);
  });

  it('sends rebuild with force, so it recreates without config drift', async () => {
    const api = new FakeApi();
    const jobs = new Jobs(async () => api.asApi(), {});
    jobs.start('rebuild', 'web-1', '/cfg');
    await vi.waitFor(() => expect(jobs.list()[0].state).toBe('done'));
    expect(api.calls[0].params).toMatchObject({ instance: 'web-1', force: true });
  });

  it('keeps a failed verb\'s exit and message', async () => {
    const failure = Object.assign(new Error('devsandbox start: exit 1'), { data: { exit: 1, instance: 'web-1' } });
    const api = new FakeApi({
      start: () => {
        throw failure;
      },
    });
    const jobs = new Jobs(async () => api.asApi(), {});
    jobs.start('start', 'web-1', '/cfg');
    await vi.waitFor(() => expect(jobs.list()[0].state).toBe('failed'));
    expect(jobs.list()[0]).toMatchObject({ exit: 1, error: 'devsandbox start: exit 1' });
  });

  it('refuses a second verb on an instance until the first ends', async () => {
    let finish = () => {};
    const api = new FakeApi({ stop: () => new Promise<void>((resolve) => (finish = resolve)) });
    const jobs = new Jobs(async () => api.asApi(), {});
    jobs.start('stop', 'web-1', '/cfg');
    expect(() => jobs.start('start', 'web-1', '/cfg')).toThrow(Busy);
    expect(() => jobs.start('start', 'web-2', '/cfg')).not.toThrow();
    await vi.waitFor(() => expect(api.calls.map((c) => c.method)).toContain('stop'));
    finish();
    await vi.waitFor(() => expect(jobs.list()[0].state).toBe('done'));
    expect(() => jobs.start('start', 'web-1', '/cfg')).not.toThrow();
  });
});
