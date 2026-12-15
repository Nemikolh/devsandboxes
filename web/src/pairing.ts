// The pairing page's loop: open a request, show its code, wait on it until it ends. An expired or
// unknown request (a restarted daemon keeps none) opens a new one by itself; a denied one waits
// for "Try again"; a 429 waits as long as the server says. Aborting cancels the request in flight.

import type { PairBusy, PairOpened, PairWaited } from '../shared/wire.ts';

export type PairingView =
  | { kind: 'opening' }
  | { kind: 'code'; code: string; name: string; note: string | null }
  | { kind: 'busy'; error: string; retryAfter: number }
  | { kind: 'denied' }
  | { kind: 'error'; error: string };

export interface Door {
  post(path: string, signal: AbortSignal): Promise<{ status: number; body: unknown }>;
  sleep(ms: number, signal: AbortSignal): Promise<void>;
}

const RETRY_MS = 3000;
const BUSY_DEFAULT_S = 10;

export async function pair(door: Door, show: (view: PairingView) => void, signal: AbortSignal): Promise<'approved' | 'denied' | 'aborted'> {
  while (!signal.aborted) {
    show({ kind: 'opening' });
    let opened;
    try {
      opened = await door.post('/api/pair', signal);
    } catch {
      if (signal.aborted) break;
      show({ kind: 'error', error: 'The server is unreachable.' });
      await door.sleep(RETRY_MS, signal);
      continue;
    }
    if (signal.aborted) break;
    if (opened.status === 429) {
      const busy = opened.body as Partial<PairBusy>;
      const retryAfter = busy.retryAfter ?? BUSY_DEFAULT_S;
      show({ kind: 'busy', error: busy.error ?? 'Too many pairing requests.', retryAfter });
      await door.sleep(retryAfter * 1000, signal);
      continue;
    }
    if (opened.status !== 200) {
      show({ kind: 'error', error: errorOf(opened) });
      await door.sleep(RETRY_MS, signal);
      continue;
    }
    const { code, name } = opened.body as PairOpened;
    show({ kind: 'code', code, name, note: null });
    const ended = await waitOn(door, (note) => show({ kind: 'code', code, name, note }), signal);
    if (ended === 'approved' || ended === 'aborted') return ended;
    if (ended === 'denied') {
      show({ kind: 'denied' });
      return 'denied';
    }
  }
  return 'aborted';
}

async function waitOn(door: Door, show: (note: string | null) => void, signal: AbortSignal): Promise<PairWaited['state'] | 'aborted'> {
  let shown: string | null = null;
  const note = (next: string | null) => {
    if (next !== shown) show((shown = next));
  };
  while (!signal.aborted) {
    let waited;
    try {
      waited = await door.post('/api/pair/wait', signal);
    } catch {
      if (signal.aborted) break;
      note('The server is unreachable, retrying.');
      await door.sleep(RETRY_MS, signal);
      continue;
    }
    if (signal.aborted) break;
    if (waited.status === 429) {
      await door.sleep(((waited.body as Partial<PairBusy>).retryAfter ?? 1) * 1000, signal);
      continue;
    }
    if (waited.status !== 200) {
      note(`${errorOf(waited)}; retrying.`);
      await door.sleep(RETRY_MS, signal);
      continue;
    }
    note(null);
    const { state } = waited.body as PairWaited;
    if (state !== 'pending') return state;
  }
  return 'aborted';
}

function errorOf(res: { status: number; body: unknown }): string {
  return (res.body as { error?: string } | null)?.error ?? `HTTP ${res.status}`;
}

export function formatCode(code: string): string {
  return /^\d{6}$/.test(code) ? `${code.slice(0, 3)} ${code.slice(3)}` : code;
}
