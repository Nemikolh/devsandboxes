import { describe, expect, it, vi } from 'vitest';
import { formatCode, pair, type PairingView } from './pairing.ts';

type Reply = { status: number; body: unknown } | Error;

function door(replies: Record<string, Reply[]>) {
  const posted: string[] = [];
  const slept: number[] = [];
  return {
    posted,
    slept,
    door: {
      post: async (path: string) => {
        posted.push(path);
        const reply = replies[path].shift();
        if (reply === undefined) throw new Error(`no reply left for ${path}`);
        if (reply instanceof Error) throw reply;
        return reply;
      },
      sleep: async (ms: number) => void slept.push(ms),
    },
  };
}

const opened = (code: string) => ({ status: 200, body: { code, name: 'iPhone · Safari' } });
const waited = (state: string) => ({ status: 200, body: { state } });

async function run(replies: Record<string, Reply[]>) {
  const d = door(replies);
  const views: PairingView[] = [];
  const outcome = await pair(d.door, (v) => views.push(v), new AbortController().signal);
  return { outcome, views, posted: d.posted, slept: d.slept };
}

describe('pair', () => {
  it('shows the code and waits until approved', async () => {
    const r = await run({ '/api/pair': [opened('482913')], '/api/pair/wait': [waited('pending'), waited('approved')] });
    expect(r.outcome).toBe('approved');
    expect(r.views).toContainEqual({ kind: 'code', code: '482913', name: 'iPhone · Safari', note: null });
    expect(r.posted).toEqual(['/api/pair', '/api/pair/wait', '/api/pair/wait']);
  });

  it('opens a new request when one expires or is unknown, and stops at a denial', async () => {
    const r = await run({
      '/api/pair': [opened('111111'), opened('222222'), opened('333333')],
      '/api/pair/wait': [waited('expired'), waited('unknown'), waited('denied')],
    });
    expect(r.outcome).toBe('denied');
    expect(r.views.filter((v) => v.kind === 'code').map((v) => v.code)).toEqual(['111111', '222222', '333333']);
    expect(r.views.at(-1)).toEqual({ kind: 'denied' });
  });

  it('waits as long as a 429 says before opening again', async () => {
    const r = await run({
      '/api/pair': [{ status: 429, body: { error: 'retry in 7s', retryAfter: 7 } }, opened('482913')],
      '/api/pair/wait': [{ status: 429, body: { error: 'too many', retryAfter: 1 } }, waited('approved')],
    });
    expect(r.outcome).toBe('approved');
    expect(r.views[1]).toEqual({ kind: 'busy', error: 'retry in 7s', retryAfter: 7 });
    expect(r.slept).toEqual([7000, 1000]);
  });

  it('keeps the code up while the server or the daemon is away, saying so', async () => {
    const r = await run({
      '/api/pair': [new Error('offline'), opened('482913')],
      '/api/pair/wait': [{ status: 503, body: { error: 'the devsandbox daemon: gone' } }, waited('approved')],
    });
    expect(r.outcome).toBe('approved');
    expect(r.views).toContainEqual({ kind: 'error', error: 'The server is unreachable.' });
    expect(r.views).toContainEqual({ kind: 'code', code: '482913', name: 'iPhone · Safari', note: 'the devsandbox daemon: gone; retrying.' });
  });

  it('cancels the wait in flight when aborted, and shows nothing after', async () => {
    const controller = new AbortController();
    const views: PairingView[] = [];
    let cancelled = false;
    const d = {
      post: (path: string, signal: AbortSignal) =>
        path === '/api/pair'
          ? Promise.resolve(opened('482913'))
          : new Promise<never>((_, reject) =>
              signal.addEventListener('abort', () => {
                cancelled = true;
                reject(new Error('aborted'));
              }),
            ),
      sleep: async () => {},
    };
    const outcome = pair(d, (v) => views.push(v), controller.signal);
    await vi.waitFor(() => expect(views.at(-1)?.kind).toBe('code'));
    controller.abort();
    expect(await outcome).toBe('aborted');
    expect([cancelled, views.at(-1)?.kind]).toEqual([true, 'code']);
  });

  it('stops when aborted', async () => {
    const controller = new AbortController();
    controller.abort();
    expect(await pair(door({}).door, () => {}, controller.signal)).toBe('aborted');
  });
});

describe('formatCode', () => {
  it('splits six digits in two groups', () => {
    expect([formatCode('482913'), formatCode('12')]).toEqual(['482 913', '12']);
  });
});
