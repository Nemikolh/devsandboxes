import { useEffect, useRef, useState } from 'preact/hooks';
import type { TerminalProgram } from '../shared/wire.ts';
import { DASHBOARD, Link, type Route } from './router.ts';
import { groups, type Tab } from './tabs.ts';
import { linkTone, type Link as TermLink } from './terminals.ts';

interface Props {
  tabs: Tab[];
  current: string | null;
  links: Record<string, TermLink>;
  onClose: (session: string) => void;
  onNew: (instance: string, program: TerminalProgram) => void;
}

const WIDE_WIDTH = 380;

export const terminalRoute = (tab: Tab): Route => ({ page: 'terminal', instance: tab.instance, session: tab.session });

export function SessionPicker({ tabs, current, links, onClose, onNew }: Props) {
  const [at, setAt] = useState<{ top: number; left: number | null; maxHeight: number } | null>(null);
  const button = useRef<HTMLButtonElement>(null);
  const open = at !== null;

  useEffect(() => {
    if (!open) return;
    const escape = (e: KeyboardEvent) => e.key === 'Escape' && setAt(null);
    const close = () => setAt(null);
    document.addEventListener('keydown', escape);
    window.addEventListener('resize', close);
    return () => {
      document.removeEventListener('keydown', escape);
      window.removeEventListener('resize', close);
    };
  }, [open]);

  useEffect(() => {
    if (tabs.length === 0) setAt(null);
  }, [tabs.length]);

  function toggle() {
    if (open) return setAt(null);
    const r = button.current!.getBoundingClientRect();
    const top = r.bottom + 6;
    const vv = window.visualViewport;
    const bottom = vv ? vv.offsetTop + vv.height : window.innerHeight;
    const wide = window.innerWidth >= WIDE_WIDTH + 32;
    const left = wide ? Math.max(8, Math.min(r.left, window.innerWidth - WIDE_WIDTH - 8)) : null;
    setAt({ top, left, maxHeight: Math.max(160, bottom - top - 12) });
  }

  if (tabs.length === 0) return null;
  const all = groups(tabs);
  const shown = all.flatMap((g) => g.tabs).find((x) => x.tab.session === current);
  const close = () => setAt(null);

  return (
    <>
      <button ref={button} class="picker" aria-haspopup="dialog" aria-expanded={open} onClick={toggle}>
        {shown ? (
          <>
            <span class={`dot ${linkTone(links[shown.tab.session])}`} />
            <span class="picker-label">
              <span class="mono">{shown.tab.instance}</span> · {shown.label}
            </span>
          </>
        ) : (
          <span class="picker-label">
            {tabs.length} {tabs.length === 1 ? 'session' : 'sessions'} open
          </span>
        )}
        <svg class="chevron" viewBox="0 0 12 12" aria-hidden="true">
          <path d="M3 4.5l3 3 3-3" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" />
        </svg>
      </button>
      {at && (
        <>
          <div class="dropdown-backdrop" style={{ top: `${at.top - 6}px` }} onClick={close} />
          <div
            class={at.left === null ? 'dropdown' : 'dropdown anchored'}
            role="dialog"
            aria-label="Sessions"
            style={{ top: `${at.top}px`, maxHeight: `${at.maxHeight}px`, ...(at.left === null ? {} : { left: `${at.left}px`, width: `${WIDE_WIDTH}px` }) }}
          >
            <Link to={DASHBOARD} class={current === null ? 'sheet-row current' : 'sheet-row'} aria-current={current === null ? 'page' : undefined} onNavigate={close}>
              Dashboard
            </Link>
            {all.map((g) => (
              <div class="sheet-group" key={g.instance}>
                <div class="sheet-group-head">
                  <span class="mono">{g.instance}</span>
                  <span class="spacer" />
                  <button class="btn small" onClick={() => (close(), onNew(g.instance, 'shell'))}>
                    + Shell
                  </button>
                  <button class="btn small" onClick={() => (close(), onNew(g.instance, 'zidane'))}>
                    + zidane
                  </button>
                </div>
                {g.tabs.map(({ tab, label }) => (
                  <div class={tab.session === current ? 'sheet-row current' : 'sheet-row'} key={tab.session}>
                    <Link to={terminalRoute(tab)} class="sheet-link" aria-current={tab.session === current ? 'page' : undefined} onNavigate={close}>
                      <span class={`dot ${linkTone(links[tab.session])}`} />
                      {label}
                    </Link>
                    <button class="tab-close" aria-label={`Close the ${label} tab; the session keeps running`} onClick={() => onClose(tab.session)}>
                      <CloseIcon />
                    </button>
                  </div>
                ))}
              </div>
            ))}
            <p class="sheet-note detail">Closing a tab leaves its session running; End it from the terminal or the instance's card.</p>
          </div>
        </>
      )}
    </>
  );
}

function CloseIcon() {
  return (
    <svg viewBox="0 0 12 12" aria-hidden="true">
      <path d="M3 3l6 6M9 3l-6 6" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" />
    </svg>
  );
}
