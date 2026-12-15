import { useEffect, useState } from 'preact/hooks';
import { renderSVG } from 'uqr';
import type { Pairing } from '../shared/wire.ts';

export function PairPhone({ onClose }: { onClose: () => void }) {
  const [pairing, setPairing] = useState<Pairing | null>(null);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    void (async () => {
      const res = await fetch('/api/pairings', { method: 'POST' });
      const body = (await res.json().catch(() => ({}))) as Partial<Pairing> & { error?: string };
      if (!res.ok || !body.url || !body.expires) return setError(body.error ?? `HTTP ${res.status}`);
      setPairing({ url: body.url, expires: body.expires });
    })();
  }, []);

  return (
    <div class="modal-backdrop" onClick={onClose}>
      <div class="modal" role="dialog" aria-label="Pair a phone" onClick={(e) => e.stopPropagation()}>
        <h2>Pair a phone</h2>
        {error && <p class="banner bad">{error}</p>}
        {pairing && (
          <>
            <div class="qr" dangerouslySetInnerHTML={{ __html: renderSVG(pairing.url, { border: 2 }) }} />
            <p class="detail">
              Scan it on the same network. One use, until {new Date(pairing.expires).toLocaleTimeString()}.
            </p>
            <code class="pair-url">{pairing.url}</code>
          </>
        )}
        <button onClick={onClose}>Done</button>
      </div>
    </div>
  );
}
