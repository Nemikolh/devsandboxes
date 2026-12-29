import { useCallback, useEffect, useMemo, useState } from 'preact/hooks';
import type { Job, JobOutput, SessionInfo, State, TerminalProgram, Unpaired, Verb } from '../shared/wire.ts';
import { LiveTerminal } from './live.ts';
import { PairPhone } from './PairPhone.tsx';
import { Pairing } from './Pairing.tsx';
import { DASHBOARD, Link, navigate, useRoute, type Route } from './router.ts';
import { SessionPicker, terminalRoute } from './SessionPicker.tsx';
import { closeTab, labelOf, loadTabs, mint, openTab, replaceSession, saveTabs, tabFor, type Tab } from './tabs.ts';
import { TerminalActions, TerminalView } from './Terminal.tsx';
import { Terminals } from './terminals.ts';
import { group, plain, rootLabel, type Gauge, type InstanceView, type RootView } from './view.ts';
import { useMedia, useVisibleBox } from './viewport.ts';

const VERB_LABEL: Record<Verb, string> = { start: 'Start', stop: 'Stop', rebuild: 'Rebuild' };
const NARROW = '(max-width: 860px)';
const RETRY_MS = 3000;

const terminals = new Terminals((tab) => new LiveTerminal(tab));

interface Sessions {
  of: (instance: string) => SessionInfo[];
  open: (instance: string, program: TerminalProgram) => void;
  attach: (instance: string, session: SessionInfo) => void;
  end: (instance: string, session: SessionInfo) => void;
}

type Door = { kind: 'checking' } | { kind: 'paired' } | { kind: 'unpaired'; stale: boolean } | { kind: 'down'; error: string };

export function App() {
  const [door, setDoor] = useState<Door>({ kind: 'checking' });

  const check = useCallback(async () => {
    const down = (error: string) => setDoor((d) => (d.kind === 'paired' ? d : { kind: 'down', error }));
    let res: Response;
    try {
      res = await fetch('/api/me');
    } catch {
      return down('The server is unreachable, retrying.');
    }
    if (res.ok) return setDoor({ kind: 'paired' });
    const body = (await res.json().catch(() => ({}))) as Partial<Unpaired> & { error?: string };
    if (res.status === 401) return setDoor({ kind: 'unpaired', stale: body.stale === true });
    down(`${body.error ?? `HTTP ${res.status}`}; retrying.`);
  }, []);

  useEffect(() => void check(), [check]);
  useEffect(() => {
    if (door.kind !== 'down') return;
    const retry = setTimeout(() => void check(), RETRY_MS);
    return () => clearTimeout(retry);
  }, [door, check]);

  if (door.kind === 'paired') return <Dashboard onLost={check} />;
  if (door.kind === 'unpaired') return <Pairing stale={door.stale} onPaired={check} />;
  return (
    <div class="door">
      <div class="door-card">
        <span class="logo" aria-hidden="true" />
        <p class={door.kind === 'down' ? 'banner bad' : 'detail'}>{door.kind === 'down' ? door.error : 'Connecting…'}</p>
      </div>
    </div>
  );
}

function Dashboard({ onLost }: { onLost: () => void }) {
  const [state, setState] = useState<State | null>(null);
  const [outputs, setOutputs] = useState<Record<number, string>>({});
  const [stream, setStream] = useState<'connecting' | 'open' | 'lost'>('connecting');
  const [selected, setSelected] = useState<number | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [pairing, setPairing] = useState(false);
  const [attempt, setAttempt] = useState(0);
  const [tabs, setTabs] = useState<Tab[]>(() => loadTabs(localStorage));
  const [links, setLinks] = useState(() => terminals.links());
  const route = useRoute();
  const narrow = useMedia(NARROW);
  const box = useVisibleBox();

  useEffect(() => saveTabs(localStorage, tabs), [tabs]);
  useEffect(() => terminals.subscribe(() => setLinks(terminals.links())), []);
  useEffect(() => terminals.retain(new Set(tabs.map((t) => t.session))), [tabs]);
  useEffect(() => {
    if (!narrow && route.page === 'activity') navigate(DASHBOARD, { replace: true });
  }, [narrow, route.page]);

  useEffect(() => {
    const source = new EventSource('/api/events');
    let retry: ReturnType<typeof setTimeout> | undefined;
    source.onopen = () => setStream('open');
    source.onerror = () => {
      setStream('lost');
      onLost();
      if (source.readyState === EventSource.CLOSED) retry = setTimeout(() => setAttempt((a) => a + 1), RETRY_MS);
    };
    source.addEventListener('state', (e) => setState(JSON.parse(e.data) as State));
    source.addEventListener('output', (e) => {
      const { job, data } = JSON.parse(e.data) as JobOutput;
      setOutputs((all) => ({ ...all, [job]: (all[job] ?? '') + data }));
    });
    return () => {
      source.close();
      clearTimeout(retry);
    };
  }, [attempt]);

  const shownTab = route.page === 'terminal' ? (tabs.find((t) => t.session === route.session) ?? null) : null;

  useEffect(() => {
    if (route.page !== 'terminal' || shownTab || !state) return;
    const known = state.sessions[route.instance]?.find((s) => s.id === route.session);
    const program = known && known.program !== 'other' ? known.program : 'shell';
    setTabs((t) => openTab(t, { instance: route.instance, program, session: route.session }));
  }, [route, shownTab, state]);

  const roots = useMemo(() => (state ? group(state) : []), [state]);
  const jobs = state ? [...state.jobs].reverse() : [];
  const shown = jobs.find((j) => j.id === selected) ?? jobs[0] ?? null;
  const runningJobs = jobs.filter((j) => j.state === 'running').length;

  async function act(verb: Verb, instance: InstanceView) {
    if (verb === 'rebuild' && !confirm(`Rebuild ${instance.name}? Its container is recreated from the config; the worktree and branch stay.`)) return;
    setError(null);
    const res = await fetch('/api/actions', {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ verb, instance: instance.name }),
    });
    const body = (await res.json().catch(() => ({}))) as { job?: Job; error?: string };
    if (!res.ok) return setError(body.error ?? `${verb} ${instance.name}: HTTP ${res.status}`);
    if (body.job) setSelected(body.job.id);
  }

  async function endSession(instance: string, session: string): Promise<boolean> {
    setError(null);
    const res = await fetch('/api/sessions/end', {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ instance, session }),
    });
    if (res.ok) return true;
    const body = (await res.json().catch(() => ({}))) as { error?: string };
    setError(body.error ?? `end ${session} in ${instance}: HTTP ${res.status}`);
    return false;
  }

  function show(tab: Tab) {
    setTabs((t) => openTab(t, tab));
    navigate(terminalRoute(tab));
  }

  function close(session: string) {
    const { tabs: rest, next } = closeTab(tabs, session);
    setTabs(rest);
    if (route.page === 'terminal' && route.session === session) navigate(next ? terminalRoute(next) : DASHBOARD, { replace: true });
  }

  const newSession = (instance: string, program: TerminalProgram) => show({ instance, program, session: mint() });

  const sessions: Sessions = {
    of: (instance) => state?.sessions[instance] ?? [],
    open: (instance, program) => {
      const open = tabFor(tabs, instance, program);
      if (open) navigate(terminalRoute(open));
      else newSession(instance, program);
    },
    attach: (instance, s) => {
      const program = s.program;
      if (program !== 'other') show({ instance, program, session: s.id });
    },
    end: async (instance, s) => {
      if (!confirm(`End this ${programLabel(s)} session in ${instance}? Whatever runs in it stops.`)) return;
      if (await endSession(instance, s.id)) close(s.id);
    },
  };

  const current = shownTab?.session ?? null;
  const tabsProps = { tabs, current, links, onClose: close, onNew: newSession };
  const onTerminal = route.page === 'terminal';

  return (
    <div
      class={onTerminal ? 'app on-terminal' : 'app'}
      style={onTerminal && box ? { top: `${box.top}px`, height: `${box.height}px` } : undefined}
    >
      <div class="top">
        <header class="topbar">
          <Link
            to={DASHBOARD}
            class={onTerminal ? 'brand back' : 'brand'}
            aria-label={onTerminal ? 'Back to the dashboard' : 'Dashboard'}
            title={onTerminal ? 'Back to the dashboard' : 'Dashboard'}
            aria-current={route.page === 'dashboard' ? 'page' : undefined}
          >
            {onTerminal && <BackIcon />}
            <span class="logo" aria-hidden="true" />
            {!onTerminal && !(narrow && tabs.length > 0) && <span class="brand-name">devsandbox</span>}
          </Link>
          <SessionPicker {...tabsProps} />
          <span class="spacer" />
          {shownTab && <TerminalActions live={terminals.get(shownTab)} onEnded={() => close(shownTab.session)} onError={setError} />}
          <Connection stream={stream} state={state} compact={onTerminal || (narrow && tabs.length > 0)} quiet={onTerminal} />
          {!onTerminal && (
            <button class="btn ghost pair" onClick={() => setPairing(true)} aria-label="Pair a phone" title="Pair a phone">
              <QrIcon />
              {!narrow && <span>Pair a phone</span>}
            </button>
          )}
        </header>
        {narrow && !onTerminal && <PaneSwitch route={route} runningJobs={runningJobs} />}
      </div>
      {error && (
        <div class="banner bad" role="alert">
          <span>{error}</span>
          <button class="btn ghost small" onClick={() => setError(null)}>
            Dismiss
          </button>
        </div>
      )}
      {onTerminal ? (
        shownTab ? (
          <TerminalView
            key={shownTab.session}
            live={terminals.get(shownTab)}
            label={labelOf(tabs, shownTab.session) ?? shownTab.program}
            onRestart={() => {
              const next = mint();
              setTabs((t) => replaceSession(t, shownTab.session, next));
              navigate({ page: 'terminal', instance: shownTab.instance, session: next }, { replace: true });
            }}
          />
        ) : (
          <p class="empty pane">Opening the session…</p>
        )
      ) : (
        <div class="panes">
          {!(narrow && route.page === 'activity') && (
            <main class="pane sandboxes-pane">
              {!state && <p class="empty">Connecting to the server…</p>}
              {state && roots.length === 0 && <p class="empty">No config roots yet: run a sandbox once with the CLI.</p>}
              {roots.map((root) => (
                <Root key={root.root} root={root} act={act} sessions={sessions} />
              ))}
            </main>
          )}
          {!(narrow && route.page !== 'activity') && (
            <aside class="pane activity-pane">
              {!narrow && <h2 class="pane-title">Activity</h2>}
              {jobs.length === 0 && <p class="empty">Nothing started from here yet.</p>}
              {jobs.length > 0 && (
                <ul class="jobs">
                  {jobs.map((job) => (
                    <li key={job.id}>
                      <button class={job.id === shown?.id ? 'job current' : 'job'} onClick={() => setSelected(job.id)}>
                        <span class={`dot ${jobTone(job)}`} />
                        <span class="job-what">
                          {job.verb} <span class="mono">{job.instance}</span>
                        </span>
                        <small>{jobLabel(job)}</small>
                      </button>
                    </li>
                  ))}
                </ul>
              )}
              {shown && <pre class="log">{plain(outputs[shown.id] ?? '') || 'No output yet.'}</pre>}
            </aside>
          )}
        </div>
      )}
      {pairing && <PairPhone onClose={() => setPairing(false)} />}
    </div>
  );
}

function PaneSwitch({ route, runningJobs }: { route: Route; runningJobs: number }) {
  return (
    <nav class="pane-switch" aria-label="View">
      <Link to={DASHBOARD} aria-current={route.page === 'dashboard' ? 'page' : undefined}>
        Sandboxes
      </Link>
      <Link to={{ page: 'activity' }} aria-current={route.page === 'activity' ? 'page' : undefined}>
        Activity
        {runningJobs > 0 && <span class="count busy">{runningJobs}</span>}
      </Link>
    </nav>
  );
}

function Connection({ stream, state, compact, quiet }: { stream: string; state: State | null; compact: boolean; quiet: boolean }) {
  const [tone, text] =
    stream === 'lost'
      ? ['bad', 'server unreachable, retrying']
      : !state
        ? ['unknown', 'connecting']
        : !state.daemon.connected
          ? ['bad', `daemon: ${state.daemon.error ?? 'connecting'}`]
          : ['ok', 'live'];
  if (quiet && tone === 'ok') return null;
  return (
    <span class={compact ? `chip connection compact ${tone}` : `chip connection ${tone}`} title={text} aria-label={text}>
      {!compact && text}
    </span>
  );
}

interface RootProps {
  root: RootView;
  act: (verb: Verb, i: InstanceView) => void;
  sessions: Sessions;
}

function Root({ root, act, sessions }: RootProps) {
  const label = rootLabel(root.root);
  return (
    <section class="root">
      <header class="root-head" title={root.root}>
        <h2>{label.name}</h2>
        {label.parent && <span class="root-path">{label.parent}</span>}
      </header>
      {root.error && <p class="banner bad">{root.error}</p>}
      {root.snapshotError && <p class="banner bad">{root.snapshotError}</p>}
      {root.sandboxes.map((sb) => (
        <div class="sandbox" key={sb.name}>
          <h3>
            {sb.name}
            <span class="count">{sb.instances.length}</span>
          </h3>
          {sb.instances.length === 0 ? (
            <p class="empty">No instances.</p>
          ) : (
            <div class="cards">
              {sb.instances.map((i) => (
                <Instance key={i.name} instance={i} act={act} sessions={sessions} />
              ))}
            </div>
          )}
        </div>
      ))}
    </section>
  );
}

function Instance({ instance: i, act, sessions }: { instance: InstanceView } & Omit<RootProps, 'root'>) {
  const tone = i.running ? 'busy' : i.status.tone;
  const terminal = i.terminal && i.running === null;
  const open = sessions.open;
  const running = i.terminal ? sessions.of(i.name) : [];
  return (
    <article class={`card tone-${tone}`}>
      <div class="card-head">
        <span class="instance-name">{i.name}</span>
        <span class={`chip ${tone}`}>{i.running ? `${i.running.verb}…` : i.status.label}</span>
      </div>
      {(i.status.detail || i.drift) && (
        <div class="card-meta">
          {i.drift && (
            <span class="badge" title="The config changed since this container was made">
              config changed
            </span>
          )}
          {i.status.detail && <span class="detail">{i.status.detail}</span>}
        </div>
      )}
      {(i.cpu || i.mem) && (
        <div class="gauges">
          {i.cpu && <Meter name="CPU" gauge={i.cpu} title="CPU, as a share of one core" />}
          {i.mem && <Meter name="MEM" gauge={i.mem} title="Memory" />}
        </div>
      )}
      {running.length > 0 && <SessionList instance={i.name} running={running} sessions={sessions} />}
      {i.noTerminal && (
        <p class="no-terminal">
          {i.noTerminal.why}
          {i.noTerminal.command && <code>{i.noTerminal.command}</code>}
        </p>
      )}
      {(terminal || i.actions.length > 0) && (
        <div class="card-actions">
          {terminal && (
            <>
              <button class="btn primary" onClick={() => open(i.name, 'shell')}>
                Shell
              </button>
              <button class="btn primary soft" onClick={() => open(i.name, 'zidane')}>
                zidane
              </button>
            </>
          )}
          {i.actions.map((verb) => (
            <button key={verb} class={verb === 'start' ? 'btn primary' : 'btn'} disabled={i.running !== null} onClick={() => act(verb, i)}>
              {VERB_LABEL[verb]}
            </button>
          ))}
        </div>
      )}
    </article>
  );
}

function SessionList({ instance, running, sessions }: { instance: string; running: SessionInfo[]; sessions: Sessions }) {
  return (
    <details class="sessions">
      <summary>
        <span class="sessions-count">
          {running.length} {running.length === 1 ? 'session' : 'sessions'} running
        </span>
        <svg class="chevron" viewBox="0 0 12 12" aria-hidden="true">
          <path d="M3 4.5l3 3 3-3" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" />
        </svg>
      </summary>
      <ul>
        {running.map((s) => (
          <li key={s.id} class="session-row">
            <span class="session-what" title={s.command}>
              <span class="session-program">{programLabel(s)}</span>
              <span class="detail">since {since(s.started)}</span>
            </span>
            {s.program !== 'other' && (
              <button class="btn small" onClick={() => sessions.attach(instance, s)}>
                Open
              </button>
            )}
            <button class="btn small danger" onClick={() => sessions.end(instance, s)}>
              End
            </button>
          </li>
        ))}
      </ul>
    </details>
  );
}

function programLabel(s: SessionInfo): string {
  return s.program === 'other' ? (s.command.split(' ')[0] || 'session') : s.program;
}

function since(started: string): string {
  const at = new Date(started);
  if (Number.isNaN(at.getTime())) return started;
  const time = at.toLocaleTimeString([], { hour: '2-digit', minute: '2-digit' });
  return at.toDateString() === new Date().toDateString() ? time : `${at.toLocaleDateString([], { month: 'short', day: 'numeric' })} ${time}`;
}

function Meter({ name, gauge, title }: { name: string; gauge: Gauge; title: string }) {
  const tone = gauge.ratio === null ? null : gauge.ratio < 0.6 ? 'ok' : gauge.ratio < 0.85 ? 'busy' : 'bad';
  return (
    <div class="meter" title={`${title}: ${gauge.detail}`}>
      <span class="meter-head">
        <span class="meter-name">{name}</span>
        <span class="meter-value">{gauge.label}</span>
      </span>
      {gauge.ratio !== null && (
        <span class="meter-track">
          <span class={`meter-fill ${tone}`} style={{ width: `${Math.max(gauge.ratio * 100, 2)}%` }} />
        </span>
      )}
    </div>
  );
}

function BackIcon() {
  return (
    <svg class="back-icon" viewBox="0 0 16 16" aria-hidden="true">
      <path d="M10 3L5 8l5 5" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" />
    </svg>
  );
}

function QrIcon() {
  return (
    <svg class="icon" viewBox="0 0 24 24" aria-hidden="true">
      <path d="M3 3h7v7H3zM14 3h7v7h-7zM3 14h7v7H3z" fill="none" stroke="currentColor" stroke-width="2" />
      <path d="M14 14h3v3h-3zM18 18h3v3h-3zM14 19h2v2h-2zM19 14h2v2h-2z" fill="currentColor" />
    </svg>
  );
}

function jobTone(job: Job): string {
  return job.state === 'running' ? 'busy' : job.state === 'done' ? 'ok' : 'bad';
}

function jobLabel(job: Job): string {
  if (job.state === 'running') return job.phase ?? 'running';
  if (job.state === 'done') return 'done';
  return job.exit === null ? 'failed' : `failed (exit ${job.exit})`;
}
