/**
 * DOM driver for one mini dashboard (`components/MiniTui.astro`) over the
 * `mini-tui` state machine: keyboard and pointer input, the optional autoplay
 * while it's on screen, and `render(state)`. Everything is scoped to the
 * widget's root and to the returned controller, so a page can mount several;
 * hosts (the landing diagram, a docs tutorial) watch it with `subscribe` and
 * drive it with `setState` / `dispatch`.
 *
 * `autoplay` and `interactive` default to the root's `data-tui-autoplay` /
 * `data-tui-interactive`. The autoplay plays `TIMELINE` only while `observe`
 * (default: the root) is at least 45% visible, re-arming the pending step's
 * full pause when it comes back; reduced motion or no IntersectionObserver
 * skip it, and the first user input (a `dispatch` with `user`) ends it for
 * good. `setState` lets a running autoplay carry on from the state's `step`;
 * `subscribe` calls back at once with the current state as both arguments.
 *
 * The widget is one tab stop: its buttons stay out of the tab order but work
 * with a pointer, and Tab, `/`, ⌘K and other modified keys fall through to
 * the page, even from the terminal; only ctrl-] is the widget's. Rendering
 * only writes, text as text nodes, never HTML; the one layout read, keeping
 * the selected row in view, waits for a frame.
 */
import {
  buildLogFor,
  buildLogTitle,
  CTRL_BRACKET,
  INITIAL,
  TABS,
  configLines,
  configTitle,
  describe,
  detailLines,
  helpMode,
  hintFor,
  inspectLines,
  inspectTitle,
  instanceCells,
  isHandledKey,
  jsonSpans,
  keycapFor,
  logsFor,
  logsTitle,
  playing,
  portCells,
  reduce,
  removeHint,
  runRenameHint,
  sandboxCells,
  selectedName,
  settled,
  stopStartHint,
  suspendedLines,
  termRows,
  termTabLabel,
  tomlSpans,
  totalsLine,
  usedBy,
  type Event,
  type Line,
  type State,
  type Tab,
  TIMELINE,
  SANDBOX,
  SANDBOX_ROW,
} from '../lib/mini-tui';

const FLASH_MS = 320;
const MESSAGE_MS = 2600;
const BUILD_MS = 2400;

export interface MiniTuiOptions {
  autoplay?: boolean;
  observe?: Element;
  interactive?: boolean;
  media?: string;
  initial?: State;
}

export type Listener = (state: State, prev: State) => void;

export interface MiniTui {
  readonly root: HTMLElement;
  getState(): State;
  dispatch(event: Event, opts?: { user?: boolean }): void;
  setState(state: State): void;
  subscribe(listener: Listener): () => void;
  stopAutoplay(): void;
}

const flag = (el: Element, name: string, on: boolean) => el.toggleAttribute(name, on);

export function mountMiniTui(root: HTMLElement, opts: MiniTuiOptions = {}): MiniTui {
  const all = <T extends Element = HTMLElement>(sel: string) => [...root.querySelectorAll<T>(sel)];
  const one = (sel: string) => root.querySelector<HTMLElement>(sel);
  const hint = one('[data-tui-hint]');
  const live = one('[data-tui-live]');
  const helpOverlay = one('[data-tui-help-overlay]');
  const body = one('.tui-body');
  const termPane = one('[data-tui-term]');
  const termTabs = one('[data-tui-term-tabs]');
  const termScreen = one('[data-tui-term-screen]');

  const interactive = opts.interactive ?? root.dataset.tuiInteractive !== 'false';
  const media = opts.media ? window.matchMedia(opts.media) : null;
  const reducedMotion = window.matchMedia('(prefers-reduced-motion: reduce)').matches;
  const autoplay =
    (opts.autoplay ?? root.dataset.tuiAutoplay === 'true') && !reducedMotion && 'IntersectionObserver' in window;

  let state: State = opts.initial ?? (autoplay ? INITIAL : settled());
  const listeners = new Set<Listener>();
  let timer = 0;
  let messageTimer = 0;
  let visible = false;

  const rowsEl = one('[data-tui-rows]');
  const groupRow = one('[data-tui-group]');
  const detail = one('[data-tui-detail]');
  const ports = one('[data-tui-ports]');
  const portRows = one('[data-tui-port-rows]');
  const logsView = one('[data-tui-view="logs"]');
  const configView = one('[data-tui-view="config"]');
  const promptInput = one('[data-tui-prompt-input]');
  const promptHint = one('[data-tui-prompt-hint]');
  const suspended = one('[data-tui-suspended]');
  const suspendedOut = one('[data-tui-suspended-lines]');
  const confirm = one('[data-tui-confirm]');
  const confirmQuestion = one('[data-tui-confirm-question]');
  const builds = new Map<string, number>();

  function render(s: State) {
    const sel = selectedName(s);
    for (const el of all('[data-tui-tab]')) {
      const on = el.dataset.tuiTab === s.tab;
      flag(el, 'data-active', on);
      el.setAttribute('aria-pressed', String(on));
    }
    for (const el of all('[data-tui-panel]')) el.hidden = el.dataset.tuiPanel !== s.tab;
    for (const el of all('[data-tui-totals]')) el.textContent = totalsLine(s);
    if (groupRow) {
      groupRow.replaceChildren(...sandboxCells(s).map(cell));
      flag(groupRow, 'data-selected', s.selected === SANDBOX_ROW);
    }
    if (rowsEl) {
      rowsEl.replaceChildren(
        ...s.instances.map((i) => row(instanceCells(s, i), { tuiRow: i.name }, i.name === sel)),
        ...(s.instances.length ? [] : [row([[{ text: `  no instances — : run ${SANDBOX}`, cls: 'tui-dim' }]], {}, false)]),
      );
      if (s.instances.length > 4) requestAnimationFrame(() => keepInView(rowsEl));
    }
    detail?.replaceChildren(...detailLines(s).map((l) => line('div', l)));
    for (const el of all('[data-tui-used-by]')) el.textContent = usedBy(s);
    for (const el of all('[data-tui-unread]')) {
      el.hidden = s.unread === 0;
      el.textContent = ` (${s.unread})`;
    }
    for (const el of all('[data-tui-notified]')) el.hidden = !s.notified;
    for (const el of all('[data-tui-inbox-empty]')) el.hidden = s.notified;
    for (const el of all('[data-tui-row="notify-1"]')) flag(el, 'data-unread', s.unread > 0);
    renderPorts(s);
    if (helpOverlay) helpOverlay.hidden = !s.help;
    renderViews(s);
    renderConfirm(s);
    renderTerms(s);
    renderBars(s);
    renderHint(s);
  }

  function renderPorts(s: State) {
    if (!ports || !portRows) return;
    const empty = s.ports.length === 0;
    ports.classList.toggle('tui-empty', empty);
    for (const el of all('[data-tui-ports-empty]')) el.hidden = !empty;
    for (const el of all('[data-tui-ports-head]')) el.hidden = empty;
    portRows.replaceChildren(
      ...s.ports.map((f, i) => {
        const el = row(portCells(f), { tuiPort: String(i) }, i === s.portSel);
        el.classList.add('tui-tr--ports');
        return el;
      }),
    );
  }

  function renderViews(s: State) {
    const m = s.modal;
    if (logsView) logsView.hidden = m?.kind !== 'logs' && m?.kind !== 'build';
    if (configView) configView.hidden = m?.kind !== 'config';
    if (m?.kind === 'logs' && logsView) {
      setText(logsView, '[data-tui-logs-title]', ` ${logsTitle(m.name)} `);
      fill(logsView, '[data-tui-logs-body]', logsFor(m.name).slice(m.scroll).map((t) => [{ text: t }]));
    }
    if (m?.kind === 'build' && logsView) {
      setText(logsView, '[data-tui-logs-title]', ` ${buildLogTitle(s, m.name)} `);
      fill(logsView, '[data-tui-logs-body]', buildLogFor(s, m.name).slice(m.scroll).map((t) => [{ text: t }]));
    }
    if (m?.kind === 'config' && configView) {
      setText(configView, '[data-tui-config-title]', ` ${configTitle(m)} `);
      fill(configView, '[data-tui-config-body]', configLines(m).slice(m.scroll).map(tomlSpans));
      setText(configView, '[data-tui-inspect-title]', ` ${inspectTitle(m)} `);
      fill(configView, '[data-tui-inspect-body]', inspectLines(s, m).map(jsonSpans));
    }
  }

  function renderConfirm(s: State) {
    const m = s.modal;
    if (confirm) confirm.hidden = m?.kind !== 'confirm';
    if (m?.kind === 'confirm' && confirmQuestion) confirmQuestion.textContent = m.question;
  }

  function renderBars(s: State) {
    const mode = helpMode(s);
    for (const el of all('[data-tui-help]')) el.hidden = el.dataset.tuiHelp !== mode;
    for (const el of all('[data-tui-for]')) el.hidden = !(el.dataset.tuiFor ?? '').split(' ').includes(s.tab);
    for (const el of all('[data-tui-terms-hint]')) el.hidden = s.terms.length === 0;
    for (const el of all('[data-tui-verb="s"]')) el.textContent = stopStartHint(s);
    for (const el of all('[data-tui-verb="r"]')) el.textContent = runRenameHint(s);
    for (const el of all('[data-tui-verb="d"]')) el.textContent = removeHint(s);
    const p = s.prompt;
    if (p && promptInput && promptHint) {
      promptInput.textContent = p.input;
      flag(promptHint, 'data-error', Boolean(p.error));
      if (p.error) promptHint.textContent = p.error;
      else {
        const cands = p.completion?.candidates ?? [];
        promptHint.replaceChildren(
          ...cands.flatMap((c, i) => [
            ...(i > 0 ? [document.createTextNode(' ')] : []),
            i === p.completion?.cycle ? span('tui-accent', c) : document.createTextNode(c),
          ]),
        );
      }
    }
    if (suspended) suspended.hidden = !s.suspended;
    if (s.suspended && suspendedOut) suspendedOut.replaceChildren(...suspendedLines(s.suspended).map(div));
  }

  function setText(scope: HTMLElement, sel: string, text: string) {
    const el = scope.querySelector(sel);
    if (el) el.textContent = text;
  }

  function fill(scope: HTMLElement, sel: string, lines: Line[]) {
    scope.querySelector(sel)?.replaceChildren(...lines.map((l) => line('div', l)));
  }

  function renderTerms(s: State) {
    const open = s.terms.length > 0;
    const term = s.terms[s.active];
    const focused = s.focus === 'terminal';
    if (body) {
      flag(body, 'data-terms', open);
      body.dataset.focus = s.focus;
    }
    if (!termPane || !termTabs || !termScreen) return;
    termPane.hidden = !open;
    if (!term) return;

    const tabs: Node[] = [];
    if (focused) tabs.push(span('tui-term-mark', '▶ '));
    s.terms.forEach((t, i) => {
      if (i > 0) tabs.push(document.createTextNode('  '));
      const tab = document.createElement('button');
      tab.type = 'button';
      tab.tabIndex = -1;
      tab.className = 'tui-term-tab';
      tab.dataset.tuiTermTab = String(i);
      tab.textContent = termTabLabel(t, i);
      flag(tab, 'data-active', i === s.active);
      flag(tab, 'data-exited', t.exited);
      tabs.push(tab);
    });
    termTabs.replaceChildren(...tabs);

    const rows = termRows(term).map(div);
    if (focused && !term.exited) rows.at(-1)?.append(span('tui-cursor', ''));
    termScreen.replaceChildren(...rows);
  }

  function renderHint(s: State) {
    if (!hint) return;
    const { kind, text } = hintFor(s, root.contains(document.activeElement));
    hint.hidden = !interactive && kind === 'hint';
    hint.dataset.kind = kind;
    hint.textContent = text;
  }

  function flash(key: string) {
    const cap = keycapFor(key);
    if (!cap) return;
    for (const el of all(`.tui-key[data-key="${CSS.escape(cap)}"]`)) {
      el.setAttribute('data-flash', '');
      window.setTimeout(() => el.removeAttribute('data-flash'), FLASH_MS);
    }
  }

  function commit(next: State) {
    const prev = state;
    state = next;
    render(state);
    for (const fn of listeners) fn(state, prev);
    for (const i of state.instances) {
      if (i.status === 'building' && !builds.has(i.name)) {
        const timer = window.setTimeout(() => {
          builds.delete(i.name);
          dispatch({ type: 'built', name: i.name }, false);
        }, BUILD_MS);
        builds.set(i.name, timer);
      }
    }
    dropTimersOfRowsNoLongerBuilding();
    if (state.message && state.message !== prev.message) {
      window.clearTimeout(messageTimer);
      messageTimer = window.setTimeout(() => {
        if (state.message) commit({ ...state, message: null });
      }, MESSAGE_MS);
    }
  }

  function dropTimersOfRowsNoLongerBuilding() {
    for (const [name, timer] of builds) {
      if (!state.instances.some((i) => i.name === name && i.status === 'building')) {
        window.clearTimeout(timer);
        builds.delete(name);
      }
    }
  }

  function dispatch(e: Event, user: boolean) {
    const prev = state;
    const next = reduce(state, e);
    if (next === prev) return;
    commit(next);
    if (user && live) {
      const text = describe(prev, state);
      if (text) live.textContent = text;
    }
    if (user) stopAutoplay();
  }

  function schedule() {
    window.clearTimeout(timer);
    if (!observer || !visible || !playing(state)) return;
    const { after, event } = TIMELINE[state.step];
    const lead = event.type === 'key' ? FLASH_MS : 0;
    timer = window.setTimeout(() => {
      if (event.type === 'key') flash(event.key);
      timer = window.setTimeout(() => {
        dispatch({ type: 'tick' }, false);
        schedule();
      }, lead);
    }, after - lead);
  }

  let observer: IntersectionObserver | undefined;
  function stopAutoplay() {
    window.clearTimeout(timer);
    observer?.disconnect();
    observer = undefined;
  }

  if (autoplay && playing(state)) {
    observer = new IntersectionObserver(
      ([entry]) => {
        visible = entry.isIntersecting;
        if (visible) schedule();
        else window.clearTimeout(timer);
      },
      { threshold: 0.45 },
    );
    observer.observe(opts.observe ?? root);
  }

  if (interactive) listen();

  function listen() {
    root.tabIndex = 0;
    root.setAttribute('role', 'application');
    root.setAttribute('aria-roledescription', 'interactive dashboard preview');

    root.addEventListener('keydown', (event) => {
      const ctrlBracket = isCtrlBracketOnAnyLayout(event);
      const key = ctrlBracket ? CTRL_BRACKET : event.key;
      const modified = !ctrlBracket && (event.metaKey || event.ctrlKey || event.altKey);
      if ((media && !media.matches) || modified || event.isComposing || !isHandledKey(state, key)) return;
      event.preventDefault();
      const typing = state.prompt !== null || state.suspended !== null;
      if (!typing && (state.focus === 'dashboard' || keycapFor(key) === 'Escape' || key === 'x')) flash(key);
      dispatch({ type: 'key', key }, true);
    });

    root.addEventListener('click', (event) => {
      const target = event.target as Element;
      const key = target.closest<HTMLElement>('.tui-key[data-key]')?.dataset.key;
      const tab = target.closest<HTMLElement>('[data-tui-tab]')?.dataset.tuiTab as Tab | undefined;
      const row = target.closest<HTMLElement>('[data-tui-panel="instances"] [data-tui-row]')?.dataset.tuiRow;
      const group = target.closest('[data-tui-group]');
      const port = target.closest<HTMLElement>('[data-tui-port]')?.dataset.tuiPort;
      const inTerm = target.closest('[data-tui-term]');
      const termTab = target.closest<HTMLElement>('[data-tui-term-tab]')?.dataset.tuiTermTab;
      root.focus({ preventScroll: true });
      if (state.suspended) dispatch({ type: 'key', key: ' ' }, true);
      else if (inTerm) dispatch({ type: 'focus', focus: 'terminal', term: termTab === undefined ? undefined : Number(termTab) }, true);
      else if (key) {
        flash(key);
        dispatch({ type: 'key', key }, true);
      } else if (tab && TABS.includes(tab)) dispatch({ type: 'tab', tab }, true);
      else if (row) dispatch({ type: 'select', name: row }, true);
      else if (group) dispatch({ type: 'selectSandbox' }, true);
      else if (port !== undefined) dispatch({ type: 'selectPort', index: Number(port) }, true);
      else if (state.focus === 'terminal') dispatch({ type: 'focus', focus: 'dashboard' }, true);
      else stopAutoplay();
    });

    root.addEventListener('focusin', () => renderHint(state));
    root.addEventListener('focusout', (event) => {
      if (!root.contains(event.relatedTarget as Node | null)) renderHint(state);
    });
  }

  render(state);

  return {
    root,
    getState: () => state,
    dispatch: (event, { user = false } = {}) => dispatch(event, user),
    setState(next) {
      if (next === state) return;
      commit(next);
      schedule();
    },
    subscribe(listener) {
      listeners.add(listener);
      listener(state, state);
      return () => listeners.delete(listener);
    },
    stopAutoplay,
  };
}

const isCtrlBracketOnAnyLayout = (event: KeyboardEvent): boolean =>
  event.ctrlKey && !event.metaKey && !event.altKey && (event.key === ']' || event.code === 'BracketRight');

const ONE_ROW_TALL = ' ';

function span(className: string, text: string) {
  const el = document.createElement('span');
  el.className = className;
  el.textContent = text;
  return el;
}

function div(text: string) {
  const el = document.createElement('div');
  el.textContent = text || ONE_ROW_TALL;
  return el;
}

function line(tag: 'div' | 'span', l: Line) {
  const el = document.createElement(tag);
  el.append(...l.map((s) => (s.cls ? span(s.cls, s.text) : document.createTextNode(s.text))));
  if (!l.some((s) => s.text)) el.textContent = ONE_ROW_TALL;
  return el;
}

const cell = (l: Line) => {
  const el = line('span', l);
  if (!l.length) el.textContent = '';
  return el;
};

function row(cells: Line[], data: Record<string, string>, selected: boolean) {
  const el = document.createElement('div');
  el.className = 'tui-tr tui-row';
  Object.assign(el.dataset, data);
  el.toggleAttribute('data-selected', selected);
  el.append(...cells.map(cell));
  return el;
}

function keepInView(list: HTMLElement) {
  const sel = list.querySelector<HTMLElement>('[data-selected]');
  if (!sel) return;
  const top = sel.offsetTop - list.offsetTop;
  if (top < list.scrollTop) list.scrollTop = top;
  else if (top + sel.offsetHeight > list.scrollTop + list.clientHeight) {
    list.scrollTop = top + sel.offsetHeight - list.clientHeight;
  }
}
