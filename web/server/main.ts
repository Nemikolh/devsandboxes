// `pnpm start [--port N]` / `pnpm dev`: serve the dashboard on every interface, print the link
// carrying this run's token for this machine, and a QR code with a one-time pairing link for a
// phone on the local network (Enter prints a new one). Plain HTTP: anyone who can watch the
// network can take the session.

import { randomBytes } from 'node:crypto';
import { createServer } from 'node:http';
import { networkInterfaces } from 'node:os';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { parseArgs } from 'node:util';
import { connect, type SessionsList } from 'devsandboxes';
import { spawn as spawnPty } from 'node-pty';
import { assets } from './assets.ts';
import { findBinary } from './binary.ts';
import { requireDaemon, Watcher } from './daemon.ts';
import { app, type Handler } from './http.ts';
import { Jobs } from './jobs.ts';
import { lanAddress, ownAddresses } from './network.ts';
import { PAIRING_TTL_MS, Pairings } from './pairing.ts';
import { terminalQr } from './qr.ts';
import { Sessions, type SessionTarget } from './sessions.ts';
import { terminals } from './terminal.ts';

const DEFAULT_PORT = 7690;
const webDir = join(dirname(fileURLToPath(import.meta.url)), '..');

const { values } = parseArgs({
  options: { port: { type: 'string' }, dev: { type: 'boolean', default: false } },
});
const port = values.port === undefined ? DEFAULT_PORT : Number(values.port);
if (!Number.isInteger(port) || port < 0 || port > 65535) {
  console.error(`devsandbox web: --port must be a port number, got \`${values.port}\``);
  process.exit(2);
}

let binary: string;
try {
  binary = findBinary(process.env);
} catch (e) {
  console.error(`devsandbox web: ${(e as Error).message}`);
  process.exit(1);
}
process.env.DEVSANDBOX_BINARY = binary;

const env = Object.fromEntries(
  Object.entries(process.env).filter((e): e is [string, string] => e[1] !== undefined),
);
const token = randomBytes(24).toString('base64url');
const daemon = requireDaemon(() => connect({ name: 'web' }));
const watcher = new Watcher(daemon);
const jobs = new Jobs(daemon, env);
const server = createServer();
const pairings = new Pairings();
let bound = port;

const HOSTS_TTL_MS = 5000;
let hostsSeen = { at: 0, set: new Set<string>() };
function hosts(): ReadonlySet<string> {
  if (Date.now() - hostsSeen.at > HOSTS_TTL_MS) hostsSeen = { at: Date.now(), set: ownAddresses(networkInterfaces()) };
  return hostsSeen.set;
}

function pairUrl(code: string): string | null {
  const lan = lanAddress(networkInterfaces());
  return lan && `http://${lan}:${bound}/pair?code=${code}`;
}

function printPairing(): void {
  const url = pairUrl(pairings.mint().code);
  if (url === null) return console.log('devsandbox web: no network address a phone could reach');
  const minutes = PAIRING_TTL_MS / 60_000;
  console.log(`\n${terminalQr(url)}\n`);
  console.log(`phone on this network: ${url}`);
  console.log(`(one use, expires in ${minutes} minutes; press Enter for a new code)`);
}

let pageAssets: Handler = assets(join(webDir, 'dist'));
if (values.dev) {
  const vite = await import('vite');
  const dev = await vite.createServer({
    root: webDir,
    appType: 'spa',
    server: { middlewareMode: true, hmr: { server } },
  });
  pageAssets = (req, res) => dev.middlewares(req, res);
}

async function endSession(root: string, instance: string, id: string): Promise<void> {
  const api = await daemon();
  try {
    await api.call('sessions.rm', { root, instance, id });
  } finally {
    await api.close();
  }
}

async function listSessions(targets: SessionTarget[]): Promise<Record<string, string[] | null>> {
  const api = await daemon();
  try {
    const answers = await Promise.allSettled(
      targets.map((t) => api.call('sessions.list', { root: t.root, instance: t.name }) as Promise<SessionsList>),
    );
    return Object.fromEntries(targets.map((t, i) => {
      const a = answers[i];
      return [t.name, a.status === 'fulfilled' ? a.value.sessions : null];
    }));
  } finally {
    await api.close();
  }
}

const sessions = new Sessions(() => watcher.view().instances, listSessions);

server.on('request', app({ token, watcher, jobs, sessions, endSession, hosts, pairings, pairUrl, assets: pageAssets }));
server.on(
  'upgrade',
  terminals({
    token,
    hosts,
    binary,
    instance: (name) => watcher.view().instances.find((i) => i.name === name),
    spawn: (file, args, size) =>
      spawnPty(file, args, { name: 'xterm-256color', ...size, cwd: process.env.HOME ?? '/', env }),
  }),
);
server.on('error', (e) => {
  console.error(`devsandbox web: ${e.message}`);
  process.exit(1);
});
server.listen(port, () => {
  const address = server.address();
  bound = typeof address === 'object' && address ? address.port : port;
  console.log(`devsandbox web: http://127.0.0.1:${bound}/?token=${token}`);
  printPairing();
  if (process.stdin.isTTY) process.stdin.on('data', printPairing);
  watcher.start();
  sessions.start();
});

for (const signal of ['SIGINT', 'SIGTERM'] as const) {
  process.on(signal, () => {
    sessions.stop();
    server.close();
    server.closeAllConnections();
    void watcher.stop().finally(() => process.exit(0));
  });
}
