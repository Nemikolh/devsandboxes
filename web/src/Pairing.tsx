import { useEffect, useState } from 'preact/hooks';
import { formatCode, pair, type Door, type PairingView } from './pairing.ts';

const door: Door = {
  post: async (path, signal) => {
    const res = await fetch(path, { method: 'POST', signal });
    return { status: res.status, body: await res.json().catch(() => null) };
  },
  sleep: (ms, signal) =>
    new Promise((resolve) => {
      const timer = setTimeout(resolve, ms);
      signal.addEventListener('abort', () => {
        clearTimeout(timer);
        resolve();
      });
    }),
};

export function Pairing({ stale, onPaired }: { stale: boolean; onPaired: () => void }) {
  const [view, setView] = useState<PairingView>({ kind: 'opening' });
  const [attempt, setAttempt] = useState(0);

  useEffect(() => {
    const controller = new AbortController();
    void pair(door, (v) => !controller.signal.aborted && setView(v), controller.signal).then((outcome) => {
      if (outcome === 'approved') onPaired();
    });
    return () => controller.abort();
  }, [attempt]);

  return (
    <div class="door">
      <main class="door-card pairing">
        <span class="logo" aria-hidden="true" />
        <h1>Pair this device</h1>
        {stale && <p class="banner bad">This browser isn't paired with this address.</p>}
        {view.kind === 'opening' && <p class="detail">Asking devsandbox for a code…</p>}
        {view.kind === 'code' && (
          <>
            <p class="pair-code" aria-label={`Code ${view.code.split('').join(' ')}`}>
              {formatCode(view.code)}
            </p>
            <p class="pair-device">{view.name}</p>
            <p>
              Approve this device on the computer running devsandbox: type this code in its dashboard{' '}
              (<code class="mono">:pair</code>) or run <code class="mono">devsandbox web approve {view.code}</code>.
            </p>
            {view.note && <p class="detail">{view.note}</p>}
          </>
        )}
        {view.kind === 'busy' && (
          <p class="banner bad" title={view.error}>
            Too many pairing requests right now: trying again in {view.retryAfter}s.
          </p>
        )}
        {view.kind === 'error' && <p class="banner bad">{view.error} Trying again shortly.</p>}
        {view.kind === 'denied' && (
          <>
            <p class="banner bad">This device was denied.</p>
            <button class="btn primary" onClick={() => setAttempt((a) => a + 1)}>
              Try again
            </button>
          </>
        )}
      </main>
    </div>
  );
}
