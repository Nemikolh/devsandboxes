import { useEffect, useReducer, useRef } from 'preact/hooks';
import { KeyBar } from './KeyBar.tsx';
import type { LiveTerminal } from './live.ts';
import { useMedia } from './viewport.ts';

function useLive(live: LiveTerminal): void {
  const [, changed] = useReducer((n: number) => n + 1, 0);
  useEffect(() => live.subscribe(() => changed(undefined)), [live]);
}

interface ViewProps {
  live: LiveTerminal;
  label: string;
  onRestart: () => void;
}

export function TerminalView({ live, label, onRestart }: ViewProps) {
  const { instance, session } = live.tab;
  const host = useRef<HTMLDivElement>(null);
  const touch = useMedia('(pointer: coarse)');
  const link = live.link;
  useLive(live);

  useEffect(() => {
    live.attach(host.current!);
    return () => live.detach();
  }, [live]);

  return (
    <section class="terminal-view" aria-label={`${label} in ${instance}`}>
      {link.state !== 'open' && link.state !== 'idle' && (
        <div class={link.state === 'ended' ? 'terminal-bar ended' : 'terminal-bar'} role="status" title={`session ${session}`}>
          <small class="terminal-status">{link.state === 'ended' ? link.why : 'connecting…'}</small>
          <span class="spacer" />
          {link.state === 'ended' && link.exited && (
            <button class="btn primary" onClick={onRestart}>
              Start again
            </button>
          )}
          {link.state === 'ended' && !link.exited && (
            <button class="btn primary" onClick={() => live.reconnect()}>
              Reconnect
            </button>
          )}
        </div>
      )}
      <div class="terminal-frame" ref={host} />
      {touch && live.keys && <KeyBar ctrl={live.ctrl} onKey={(key) => live.key(key)} />}
    </section>
  );
}

interface ActionsProps {
  live: LiveTerminal;
  onEnded: () => void;
  onError: (message: string) => void;
}

export function TerminalActions({ live, onEnded, onError }: ActionsProps) {
  const { instance, program, session } = live.tab;
  const touch = useMedia('(pointer: coarse)');
  useLive(live);
  const exited = live.link.state === 'ended' && live.link.exited;

  async function endSession() {
    if (!confirm(`End this ${program} session in ${instance}? Whatever runs in it stops.`)) return;
    const res = await fetch('/api/sessions/end', {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ instance, session }),
    });
    if (res.ok) return onEnded();
    const body = (await res.json().catch(() => ({}))) as { error?: string };
    onError(body.error ?? `end ${session} in ${instance}: HTTP ${res.status}`);
  }

  return (
    <>
      {touch && (
        <button class="btn ghost icon-only" aria-label="Keys a phone keyboard lacks" title="Keys a phone keyboard lacks" aria-pressed={live.keys} onClick={() => live.toggleKeys()}>
          <svg class="icon" viewBox="0 0 24 24" aria-hidden="true">
            <rect x="2.5" y="6" width="19" height="12" rx="2" fill="none" stroke="currentColor" stroke-width="1.8" />
            <path d="M6 10h1M9.5 10h1M13 10h1M16.5 10h1M7.5 14h9" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" />
          </svg>
        </button>
      )}
      {!exited && (
        <button class="btn danger end" title="Stop the session in the container" onClick={endSession}>
          End
        </button>
      )}
    </>
  );
}
