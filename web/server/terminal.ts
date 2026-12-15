// Terminals in the page: a WebSocket on `/api/terminal` runs `devsandbox exec` on a PTY here, as
// the dashboard's own terminal does. Each runs in a helper session the page names, so closing the
// tab leaves the shell (and zidane in it) running in the container, and the same id reattaches.
// Browsers let any page open a WebSocket to 127.0.0.1, so the upgrade gets the same checks as a
// write: one of this machine's own `Host`s, exact `Origin`, a verified device cookie; a device revoked
// while its terminal is open gets it closed (1008). The runtime's `exec` gives the
// container `TERM=xterm` (8 colours) whatever the PTY here says, so the program starts under
// `env` with what xterm.js renders: 256 colours and truecolor.

import type { IncomingMessage } from 'node:http';
import type { Duplex } from 'node:stream';
import type { InstanceRow } from 'devsandboxes';
import { WebSocketServer, type RawData, type WebSocket } from 'ws';
import { SESSION_ID } from '../shared/session.ts';
import { terminalReady } from '../shared/status.ts';
import { TERMINAL_PROGRAMS, type TerminalMessage, type TerminalProgram } from '../shared/wire.ts';
import type { Devices } from './devices.ts';
import { clientAddress, COOKIE, cookie, hostAllowed, sameOrigin } from './security.ts';

export interface Pty {
  onData(listener: (data: string) => void): unknown;
  onExit(listener: (e: { exitCode: number }) => void): unknown;
  write(data: string): void;
  resize(cols: number, rows: number): void;
  kill(signal?: string): void;
}

export type SpawnPty = (file: string, args: string[], size: { cols: number; rows: number }) => Pty;

export interface TerminalOptions {
  devices: Devices;
  hosts: () => ReadonlySet<string>;
  binary: string;
  instance: (name: string) => InstanceRow | undefined;
  spawn: SpawnPty;
}

export interface TerminalRequest {
  instance: string;
  session: string;
  program: TerminalProgram;
  cols: number;
  rows: number;
}

export const TERMINAL_PATH = '/api/terminal';
const MAX_SIDE = 1000;

export function terminals(o: TerminalOptions): (req: IncomingMessage, socket: Duplex, head: Buffer) => void {
  const wss = new WebSocketServer({ noServer: true, maxPayload: 1024 * 1024 });
  return (req, socket, head) => {
    const url = new URL(req.url ?? '/', 'http://localhost');
    if (url.pathname !== TERMINAL_PATH) return;
    const host = req.headers.host;
    if (!hostAllowed(host, o.hosts())) return refuse(socket, 421, 'Misdirected Request');
    if (!sameOrigin(req.headers.origin, host)) return refuse(socket, 403, 'Forbidden');
    const token = cookie(req.headers.cookie, COOKIE);
    void o.devices.device(token, clientAddress(req)).then(
      ({ device, generation }) => {
        if (socket.destroyed) return;
        if (device === null || token === undefined) return refuse(socket, 401, 'Unauthorized');
        const request = parseTerminal(url.searchParams);
        if (typeof request === 'string') return refuse(socket, 400, 'Bad Request');
        const row = o.instance(request.instance);
        if (!row || !terminalReady(row)) return refuse(socket, 409, 'Conflict');
        wss.handleUpgrade(req, socket, head, (ws) => {
          const untrack = o.devices.track(token, generation, () => ws.close(1008, 'device revoked'));
          ws.on('close', untrack);
          attach(ws, o, request);
        });
      },
      () => refuse(socket, 503, 'Service Unavailable'),
    );
  };
}

function attach(ws: WebSocket, o: TerminalOptions, request: TerminalRequest): void {
  let pty: Pty;
  try {
    pty = o.spawn(o.binary, execArgs(request), { cols: request.cols, rows: request.rows });
  } catch (e) {
    ws.close(1011, `can't start devsandbox exec: ${(e as Error).message}`.slice(0, 120));
    return;
  }
  let exited = false;
  pty.onData((data) => ws.send(data));
  pty.onExit(({ exitCode }) => {
    exited = true;
    ws.close(1000, `exit ${exitCode}`);
  });
  ws.on('message', (raw: RawData) => {
    const message = parseMessage(raw);
    if (message?.type === 'input') pty.write(message.data);
    else if (message?.type === 'resize') pty.resize(message.cols, message.rows);
  });
  ws.on('close', () => {
    if (!exited) pty.kill('SIGHUP');
  });
}

export const TERMINAL_ENV = ['TERM=xterm-256color', 'COLORTERM=truecolor'];

export const LOGIN_SHELL = [
  'sh',
  '-lc',
  'command -v zsh >/dev/null 2>&1 && exec zsh -l; command -v bash >/dev/null 2>&1 && exec bash -l; exec sh -l',
];

export function execArgs({ instance, session, program }: TerminalRequest): string[] {
  const command = program === 'zidane' ? ['zidane'] : LOGIN_SHELL;
  return ['exec', '--session', session, '-i', '-t', '--', instance, 'env', ...TERMINAL_ENV, ...command];
}

export function parseTerminal(params: URLSearchParams): TerminalRequest | string {
  const instance = params.get('instance');
  const session = params.get('session');
  const program = params.get('program') ?? 'shell';
  const cols = Number(params.get('cols'));
  const rows = Number(params.get('rows'));
  if (!instance) return 'instance must be a name';
  if (!session || !SESSION_ID.test(session)) return 'session must be <unix secs:010>-<4 hex>';
  if (!TERMINAL_PROGRAMS.includes(program as TerminalProgram)) return `program must be one of ${TERMINAL_PROGRAMS.join(', ')}`;
  if (!side(cols) || !side(rows)) return `cols and rows must be 1 to ${MAX_SIDE}`;
  return { instance, session, program: program as TerminalProgram, cols, rows };
}

export function parseMessage(raw: RawData): TerminalMessage | null {
  let value: unknown;
  try {
    value = JSON.parse(raw.toString());
  } catch {
    return null;
  }
  if (typeof value !== 'object' || value === null) return null;
  const m = value as Record<string, unknown>;
  if (m.type === 'input' && typeof m.data === 'string') return { type: 'input', data: m.data };
  if (m.type === 'resize' && side(m.cols) && side(m.rows)) return { type: 'resize', cols: m.cols, rows: m.rows };
  return null;
}

function side(n: unknown): n is number {
  return Number.isInteger(n) && (n as number) >= 1 && (n as number) <= MAX_SIDE;
}

function refuse(socket: Duplex, code: number, reason: string): void {
  socket.end(`HTTP/1.1 ${code} ${reason}\r\nConnection: close\r\nContent-Length: 0\r\n\r\n`);
}
