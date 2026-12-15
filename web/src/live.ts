// A tab's terminal: xterm.js and the `/api/terminal` WebSocket. It opens on its first attach (xterm.js
// measures its cells then, so it needs a box in the page) and connects at that size; a refit with
// no box is skipped, since it would resize the program to one row. On a touch screen, where a drag
// scrolls, the fit leaves 1px for the scrollbar instead of 14 (the fit addon takes 0 for unset).

import { FitAddon } from '@xterm/addon-fit';
import { Terminal as XTerm } from '@xterm/xterm';
import '@xterm/xterm/css/xterm.css';
import type { TerminalMessage } from '../shared/wire.ts';
import { keySequence, withCtrl, type BarKey } from './keys.ts';
import { scrollRoute, scrollSteps, type ScrollRoute } from './scrollRoute.ts';
import type { Tab } from './tabs.ts';
import type { Link, Live } from './terminals.ts';
import { attachTouchScroll } from './touchScroll.ts';

const THEME = {
  background: '#0f1115',
  foreground: '#eff0eb',
  cursor: '#eff0eb',
  black: '#000000',
  red: '#ff5c57',
  green: '#5af78e',
  yellow: '#f3f99d',
  blue: '#57c7ff',
  magenta: '#ff6ac1',
  cyan: '#9aedfe',
  white: '#f1f1f0',
  brightBlack: '#686868',
  brightRed: '#ff5c57',
  brightGreen: '#5af78e',
  brightYellow: '#f3f99d',
  brightBlue: '#57c7ff',
  brightMagenta: '#ff6ac1',
  brightCyan: '#9aedfe',
  brightWhite: '#f1f1f0',
};

export const TOUCH = matchMedia('(pointer: coarse)');

export class LiveTerminal implements Live {
  readonly tab: Tab;
  link: Link = { state: 'idle' };
  ctrl = false;
  keys = TOUCH.matches;
  readonly #host = document.createElement('div');
  readonly #listeners = new Set<() => void>();
  #term: XTerm | null = null;
  #fit = new FitAddon();
  #ws: WebSocket | null = null;
  #resize: ResizeObserver | null = null;
  #cleanup: Array<() => void> = [];

  constructor(tab: Tab) {
    this.tab = tab;
    this.#host.className = 'terminal-host';
  }

  subscribe(listener: () => void): () => void {
    this.#listeners.add(listener);
    return () => this.#listeners.delete(listener);
  }

  attach(container: HTMLElement): void {
    container.appendChild(this.#host);
    if (!this.#term) this.#open();
    this.#resize = new ResizeObserver(() => this.#refit());
    this.#resize.observe(this.#host);
    this.#refit();
    if (!this.#ws) this.#connect();
    this.#term?.focus();
  }

  detach(): void {
    this.#resize?.disconnect();
    this.#resize = null;
    this.#host.remove();
  }

  reconnect(): void {
    this.#hangUp();
    this.#connect();
  }

  toggleKeys(): void {
    this.keys = !this.keys;
    this.#changed();
  }

  key(key: BarKey): void {
    const term = this.#term;
    if (!term) return;
    if (key === 'ctrl') return this.#setCtrl(!this.ctrl);
    this.#setCtrl(false);
    term.input(keySequence(key, term.modes.applicationCursorKeysMode), true);
  }

  dispose(): void {
    this.detach();
    this.#hangUp();
    for (const c of this.#cleanup) c();
    this.#term?.dispose();
    this.#term = null;
  }

  #open(): void {
    const term = new XTerm({
      cursorBlink: true,
      fontFamily: 'ui-monospace, SFMono-Regular, Menlo, monospace',
      fontSize: 13,
      macOptionIsMeta: true,
      theme: THEME,
      ...(TOUCH.matches ? { overviewRuler: { width: 1 } } : {}),
    });
    term.loadAddon(this.#fit);
    term.open(this.#host);
    for (const [name, value] of [['autocorrect', 'off'], ['autocapitalize', 'off'], ['autocomplete', 'off'], ['spellcheck', 'false']]) {
      term.textarea?.setAttribute(name, value);
    }
    let carried = 0;
    let lastRoute: ScrollRoute | null = null;
    this.#cleanup.push(
      attachTouchScroll(this.#host, (deltaY, at) => {
        const route = scrollRoute(term.modes.mouseTrackingMode, term.buffer.active.type);
        if (route !== lastRoute) [carried, lastRoute] = [0, route];
        const rows = term.element?.querySelector('.xterm-rows');
        const { steps, carried: rest } = scrollSteps(route, carried, deltaY, rows ? rows.clientHeight / term.rows : 0);
        carried = rest;
        if (steps === 0) return;
        if (route === 'scrollback') return term.scrollLines(steps);
        const screen = term.element?.querySelector('.xterm-screen');
        const wheel = { ...at, deltaY: Math.sign(steps), deltaMode: WheelEvent.DOM_DELTA_LINE, bubbles: true, cancelable: true };
        for (let i = 0; i < Math.abs(steps); i++) screen?.dispatchEvent(new WheelEvent('wheel', wheel));
      }),
    );
    const input = term.onData((data) => {
      if (this.ctrl) {
        this.#setCtrl(false);
        data = withCtrl(data);
      }
      this.#send({ type: 'input', data });
    });
    this.#cleanup.push(() => input.dispose());
    this.#term = term;
  }

  #connect(): void {
    const term = this.#term;
    if (!term) return;
    const { instance, session, program } = this.tab;
    const query = new URLSearchParams({ instance, session, program, cols: String(term.cols), rows: String(term.rows) });
    const ws = new WebSocket(`${location.protocol === 'https:' ? 'wss' : 'ws'}://${location.host}/api/terminal?${query}`);
    this.#ws = ws;
    this.#setLink({ state: 'connecting' });
    ws.onopen = () => this.#setLink({ state: 'open' });
    ws.onmessage = (e) => term.write(typeof e.data === 'string' ? e.data : '');
    ws.onclose = (e) => {
      const why = e.reason || (e.code === 1006 ? 'refused or disconnected' : `closed (${e.code})`);
      this.#setLink({ state: 'ended', why, exited: e.reason.startsWith('exit ') });
      term.write(`\r\n\x1b[2m[${why}]\x1b[0m\r\n`);
    };
  }

  #hangUp(): void {
    const ws = this.#ws;
    if (!ws) return;
    ws.onclose = null;
    ws.close();
    this.#ws = null;
  }

  #refit(): void {
    const term = this.#term;
    if (!term || this.#host.clientWidth === 0 || this.#host.clientHeight === 0) return;
    const [cols, rows] = [term.cols, term.rows];
    this.#fit.fit();
    if (term.cols !== cols || term.rows !== rows) this.#send({ type: 'resize', cols: term.cols, rows: term.rows });
  }

  #send(m: TerminalMessage): void {
    if (this.#ws?.readyState === WebSocket.OPEN) this.#ws.send(JSON.stringify(m));
  }

  #setLink(link: Link): void {
    this.link = link;
    this.#changed();
  }

  #setCtrl(on: boolean): void {
    this.ctrl = on;
    this.#changed();
  }

  #changed(): void {
    for (const l of this.#listeners) l();
  }
}
