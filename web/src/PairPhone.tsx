import { useEffect, useState } from 'preact/hooks';
import { renderSVG } from 'uqr';
import type { Address } from '../shared/wire.ts';

export function PairPhone({ onClose }: { onClose: () => void }) {
  const [url, setUrl] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    void (async () => {
      const res = await fetch('/api/address');
      const body = (await res.json().catch(() => ({}))) as Partial<Address> & { error?: string };
      if (!res.ok) return setError(body.error ?? `HTTP ${res.status}`);
      if (!body.url) return setError('This machine has no network address a phone could reach.');
      setUrl(body.url);
    })();
  }, []);

  return (
    <div class="modal-backdrop" onClick={onClose}>
      <div class="modal" role="dialog" aria-label="Pair a phone" onClick={(e) => e.stopPropagation()}>
        <h2>Pair a phone</h2>
        {error && <p class="banner bad">{error}</p>}
        {url && (
          <>
            <div class="qr" dangerouslySetInnerHTML={{ __html: renderSVG(url, { border: 2 }) }} />
            <p class="detail">
              Scan it on the same network. The phone shows a code: type it in devsandbox's dashboard{' '}
              (<code class="mono">:pair</code>) or run <code class="mono">{'devsandbox web approve <code>'}</code>.
            </p>
            <code class="pair-url">{url}</code>
          </>
        )}
        <button onClick={onClose}>Done</button>
      </div>
    </div>
  );
}
