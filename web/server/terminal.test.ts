import { readFileSync } from 'node:fs';
import { createServer, type Server } from 'node:http';
import type { AddressInfo } from 'node:net';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import WebSocket from 'ws';
import { Devices } from './devices.ts';
import { row } from './fake.ts';
import { execArgs, LOGIN_SHELL, parseMessage, parseTerminal, terminals, TERMINAL_ENV, type Pty } from './terminal.ts';

const TOKEN = 'd'.repeat(64);
const SESSION = '1797262784-0a1f';

class FakePty implements Pty {
  written: string[] = [];
  sizes: Array<[number, number]> = [];
  killed: string[] = [];
  #data: Array<(d: string) => void> = [];
  #exit: Array<(e: { exitCode: number }) => void> = [];
  onData(listener: (d: string) => void) {
    this.#data.push(listener);
  }
  onExit(listener: (e: { exitCode: number }) => void) {
    this.#exit.push(listener);
  }
  write(data: string) {
    this.written.push(data);
  }
  resize(cols: number, rows: number) {
    this.sizes.push([cols, rows]);
  }
  kill(signal = 'SIGHUP') {
    this.killed.push(signal);
  }
  output(d: string) {
    for (const l of this.#data) l(d);
  }
  exit(exitCode: number) {
    for (const l of this.#exit) l({ exitCode });
  }
}

let server: Server;
let base: string;
let spawned: Array<{ file: string; args: string[]; size: { cols: number; rows: number }; pty: FakePty }>;
let known: Map<string, string>;
let daemonDown: boolean;
let devices: Devices;

beforeEach(async () => {
  spawned = [];
  known = new Map([[TOKEN, 'D-1']]);
  daemonDown = false;
  devices = new Devices(async (token) => {
    if (daemonDown) throw new Error('no daemon');
    return known.get(token) ?? null;
  });
  const instances = [row('web-1'), row('web-2', { status: { state: 'exited', text: 'Exited (0)' } })];
  server = createServer((_, res) => res.end());
  server.on(
    'upgrade',
    terminals({
      devices,
      hosts: () => new Set(['192.168.0.237']),
      binary: '/bin/devsandbox',
      instance: (name) => instances.find((i) => i.name === name),
      spawn: (file, args, size) => {
        const pty = new FakePty();
        spawned.push({ file, args, size, pty });
        return pty;
      },
    }),
  );
  await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve));
  base = `127.0.0.1:${(server.address() as AddressInfo).port}`;
});

afterEach(async () => {
  server.closeAllConnections();
  await new Promise((resolve) => server.close(resolve));
});

function open(query: string, headers: Record<string, string> = {}): WebSocket {
  return new WebSocket(`ws://${base}/api/terminal?${query}`, {
    headers: { cookie: `devsandbox_web=${TOKEN}`, origin: `http://${base}`, ...headers },
  });
}

function refusal(ws: WebSocket): Promise<number> {
  return new Promise((resolve) => ws.on('unexpected-response', (_, res) => resolve(res.statusCode ?? 0)));
}

const query = (extra = '') => `instance=web-1&session=${SESSION}&cols=80&rows=24${extra}`;

describe('/api/terminal', () => {
  it('runs devsandbox exec in the named session on a PTY of the page size, and relays both ways', async () => {
    const ws = open(query());
    await new Promise((resolve) => ws.on('open', resolve));
    expect(spawned.map((s) => [s.file, s.args, s.size])).toEqual([
      [
        '/bin/devsandbox',
        ['exec', '--session', SESSION, '-i', '-t', '--', 'web-1', 'env', ...TERMINAL_ENV, ...LOGIN_SHELL],
        { cols: 80, rows: 24 },
      ],
    ]);
    const { pty } = spawned[0];
    const received = new Promise((resolve) => ws.on('message', (m) => resolve(m.toString())));
    pty.output('$ ');
    expect(await received).toBe('$ ');
    ws.send(JSON.stringify({ type: 'input', data: 'ls\r' }));
    ws.send(JSON.stringify({ type: 'resize', cols: 120, rows: 40 }));
    await vi.waitFor(() => expect([pty.written, pty.sizes]).toEqual([['ls\r'], [[120, 40]]]));
    ws.terminate();
  });

  it('hangs up devsandbox exec when the page goes, leaving the session to reattach', async () => {
    const ws = open(query());
    await new Promise((resolve) => ws.on('open', resolve));
    ws.close();
    await vi.waitFor(() => expect(spawned[0].pty.killed).toEqual(['SIGHUP']));
  });

  it('closes the socket with the exit code when the program exits', async () => {
    const ws = open(query('&program=zidane'));
    await new Promise((resolve) => ws.on('open', resolve));
    expect(spawned[0].args.at(-1)).toBe('zidane');
    const closed = new Promise((resolve) => ws.on('close', (code, reason) => resolve([code, reason.toString()])));
    spawned[0].pty.exit(0);
    expect(await closed).toEqual([1000, 'exit 0']);
    expect(spawned[0].pty.killed).toEqual([]);
  });

  it('refuses another origin, a missing cookie, a foreign host, bad params and an instance not running', async () => {
    expect(await refusal(open(query(), { origin: 'http://evil.example' }))).toBe(403);
    expect(await refusal(open(query(), { cookie: '' }))).toBe(401);
    expect(await refusal(open(query(), { cookie: `devsandbox_web=${'e'.repeat(64)}` }))).toBe(401);
    expect(await refusal(open(query(), { host: 'evil.example' }))).toBe(421);
    expect(await refusal(open(`instance=web-1&session=nope&cols=80&rows=24`))).toBe(400);
    expect(await refusal(open(`instance=web-2&session=${SESSION}&cols=80&rows=24`))).toBe(409);
    expect(spawned).toEqual([]);
  });

  it('answers 503 when the daemon cannot verify the cookie', async () => {
    daemonDown = true;
    expect(await refusal(open(query()))).toBe(503);
    expect(spawned).toEqual([]);
  });

  it("closes a revoked device's terminal, hanging up exec", async () => {
    const ws = open(query());
    await new Promise((resolve) => ws.on('open', resolve));
    const closed = new Promise((resolve) => ws.on('close', (code, reason) => resolve([code, reason.toString()])));
    known.delete(TOKEN);
    await devices.changed();
    expect(await closed).toEqual([1008, 'device revoked']);
    await vi.waitFor(() => expect(spawned[0].pty.killed).toEqual(['SIGHUP']));
  });
});

describe('parsing', () => {
  it('builds the exec argv, `--` before the name so neither parses as a flag', () => {
    expect(execArgs({ instance: '-x', session: SESSION, program: 'zidane', cols: 1, rows: 1 })).toEqual([
      'exec',
      '--session',
      SESSION,
      '-i',
      '-t',
      '--',
      '-x',
      'env',
      'TERM=xterm-256color',
      'COLORTERM=truecolor',
      'zidane',
    ]);
  });

  it("runs the same login shell as exec's own fallback, so a shell from here is the one the CLI opens", () => {
    const rust = readFileSync(new URL('../../src/commands/exec.rs', import.meta.url), 'utf8');
    const constant = /pub const SHELL_FALLBACK_CMD: \[&str; 3\] = \[([\s\S]*?)\];/.exec(rust)?.[1];
    const items = [...(constant ?? '').matchAll(/"((?:[^"\\]|\\.)*)"/g)].map((m) => m[1]);
    expect(items).toEqual(LOGIN_SHELL);
  });

  it('checks the query', () => {
    const params = (q: string) => parseTerminal(new URLSearchParams(q));
    expect(params(query())).toEqual({ instance: 'web-1', session: SESSION, program: 'shell', cols: 80, rows: 24 });
    expect(params(query('&program=vim'))).toBe('program must be one of shell, zidane');
    expect(params(`instance=a&session=${SESSION}&cols=0&rows=24`)).toBe('cols and rows must be 1 to 1000');
  });

  it('keeps only well-formed messages', () => {
    const msg = (v: unknown) => parseMessage(Buffer.from(typeof v === 'string' ? v : JSON.stringify(v)));
    expect(msg({ type: 'input', data: 'x' })).toEqual({ type: 'input', data: 'x' });
    expect(msg({ type: 'resize', cols: 10, rows: 5 })).toEqual({ type: 'resize', cols: 10, rows: 5 });
    expect([msg({ type: 'resize', cols: 1e6, rows: 5 }), msg('not json'), msg({ type: 'eval' })]).toEqual([
      null,
      null,
      null,
    ]);
  });
});
