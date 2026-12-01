/**
 * The mini dashboard as a pure state machine: what the widget driver renders
 * (`scripts/mini-tui.ts`, markup `components/MiniTui.astro`) and what the
 * autoplay drives. Keys follow the real TUI (`on_key` in `src/tui/app/mod.rs`,
 * `HELP_BODY` in `src/tui/app/view.rs`), with deliberate differences, all
 * spelled out in the `?` overlay:
 *
 * - Tab is left to the browser so keyboard users can always leave the widget;
 *   ←/→ (and 1-4, like the real thing) switch tabs, and the `tab` keycap still
 *   works when clicked. The one exception is the open `:` prompt, an explicit
 *   mode where Tab completes; Esc closes it first.
 * - Esc closes VS Code, so the demo can be replayed; the dashboard can't close
 *   an editor window.
 * - Esc also leaves a focused terminal: browsers deliver `ctrl-]` unreliably
 *   across keyboard layouts and F12 opens devtools, so both still work where
 *   they arrive but Esc is the one the hints teach. Tab is not sent to the
 *   fake shell either, for the same leave-the-widget reason.
 * - The sandbox row (`▾ web`) is selected by clicking it; ↑ stops at the first
 *   instance. `r` there prefills `run web `, like the real one.
 * - Background work (`s`, `:start`, `:stop`, `:rm`, `d`, forwards) lands at
 *   once, with the message the real one shows when it finishes. `:run` runs
 *   in the background like the real one: its row shows `building` until a
 *   `built` event (the driver sends it after a pause) makes it `running`.
 *   Questions (rm's branch, cancelling a build) are a Confirm modal over the
 *   dashboard, like the real one's; the demo's `sandbox/<name>` branches were
 *   never pushed, so rm asks on every worktree instance. A Confirm question
 *   takes only its answers, other keys stay the page's. `exec`, the one
 *   command that suspends the real dashboard, shows its output in a
 *   "suspended" overlay until a key is pressed, as the real one waits for one.
 * - Cancelling a build removes the row: a cancelled `rebuild` would leave it
 *   `failed`, but the preview has no `rebuild`.
 *
 * Helpers repeat the real TUI's messages; nothing checks them against it, so
 * each names what it ports:
 *
 * - `pressKey` ← `on_key` (its precedence) in `src/tui/app/mod.rs`;
 *   `promptKey` ← `on_key_prompt` in `src/tui/app/command_line.rs`.
 * - `openTerm` ← `term_target` in `src/tui/app/terminal.rs`, with
 *   `no_container_yet` in `src/commands/mod.rs`.
 * - `scrolled` ← `scroll_key`, `openConfig` ← `open_config`, `cancelQuestion`
 *   ← `confirm_cancel_build`, all in `src/tui/app/view.rs`.
 * - `stillBuilding` ← `not_ready`, `inFlight` ← `in_flight`, both in
 *   `src/commands/mod.rs`; `noMatch` ← `commands::resolve_instance`.
 * - `buildFailed`, `heldFailed` ← `verb_status` in `src/tui/mod.rs`.
 * - `rmBranchQuestion` ← `question` in `src/commands/rm.rs`.
 * - `addForward` ← `Root::start` in `src/serve/forwards.rs`; its walk up from
 *   a taken port is `HostPort::Prefer`.
 * - The span builders (`instanceCells`, `detailLines`, `portCells`, …) ←
 *   the `draw_*` functions in `src/tui/ui.rs`.
 *
 * No DOM here: `reduce` is a plain function over plain data (unit-tested).
 */

import {
  CONFIG_HASH,
  buildLogLines,
  instanceInspect,
  logLines,
  SANDBOX,
  SANDBOX_ORIGINAL,
  SANDBOX_RESOLVED,
  SERVICE,
  SERVICE_CONTAINER,
  SERVICE_TABLE,
  serviceInspect,
  devServerPid,
} from './mini-tui-content';
import {
  type Action,
  backspace,
  candidatesFor,
  complete,
  newPrompt,
  parseLine,
  type Prompt,
  typeChar,
} from './mini-tui-spec';

export { SANDBOX, SERVICE } from './mini-tui-content';
export type { Prompt } from './mini-tui-spec';

export const TABS = ['instances', 'services', 'ports', 'inbox'] as const;
export type Tab = (typeof TABS)[number];

export const INSTANCES = ['web', 'web-2', 'web-3'] as const;
export type Instance = string;

export type AgentStatus = 'editing' | 'testing' | 'idle' | 'waiting' | 'stopped';

export const STATUS_LABEL: Record<AgentStatus, string> = {
  editing: 'editing',
  testing: 'running tests',
  idle: 'idle',
  waiting: 'waiting for you',
  stopped: 'stopped',
};

export const TAB_LABEL: Record<Tab, string> = {
  instances: 'Instances',
  services: 'Services',
  ports: 'Ports',
  inbox: 'Inbox',
};

export const NOTIFY_FROM: Instance = 'web-3';

export type RunState = 'running' | 'exited' | 'building';

export interface Inst {
  name: string;
  status: RunState;
  worktree: boolean;
  uptime: string;
  run?: string;
}

export const BASE_INSTANCES: readonly Inst[] = [
  { name: 'web', status: 'running', worktree: false, uptime: '2h05m' },
  { name: 'web-2', status: 'running', worktree: true, uptime: '48m' },
  { name: 'web-3', status: 'running', worktree: true, uptime: '12m' },
];

export const branchOf = (i: Inst): string => (i.worktree ? `sandbox/${i.name}` : 'main');

export const folderOf = (i: Inst): string => (i.worktree ? `.worktrees/${i.name}` : '../web');

export type Focus = 'dashboard' | 'terminal';

export interface Term {
  name: Instance;
  lines: readonly string[];
  input: string;
  exited: boolean;
}

export const TERM_ROWS = 7;
const INPUT_MAX = 80;
const isPrintable = (key: string): boolean => [...key].length === 1;

export const CTRL_BRACKET = 'ctrl-]';

export interface Forward {
  id: number;
  local: string;
  target: string;
  process: string | null;
  state: string;
  conns: number;
  instance: Instance;
}

export type Confirmed =
  | { type: 'cancelBuild'; instance: Instance }
  | { type: 'rmBranch'; instance: Instance };

export type Modal =
  | { kind: 'confirm'; question: string; action: Confirmed }
  | { kind: 'logs'; name: Instance; scroll: number }
  | { kind: 'build'; name: Instance; scroll: number }
  | {
      kind: 'config';
      target: 'sandbox' | 'service';
      side: 'original' | 'resolved';
      scroll: number;
      container: string | null;
    };

export interface Suspended {
  lines: readonly string[];
}

const CHANGED: Record<string, string> = { web: 'src/app.ts', 'web-2': 'src/api/users.ts' };

export const promptFor = (name: Instance): string => `root@devsandbox-${name}:/workspaces/${name}# `;

export interface State {
  instances: readonly Inst[];
  selected: number;
  tab: Tab;
  vscode: Instance | null;
  notified: boolean;
  unread: number;
  agents: Record<Instance, AgentStatus>;
  help: boolean;
  message: string | null;
  step: number;
  terms: readonly Term[];
  active: number;
  focus: Focus;
  prompt: Prompt | null;
  modal: Modal | null;
  suspended: Suspended | null;
  ports: readonly Forward[];
  portSel: number;
  nextPort: number;
}

export const SANDBOX_ROW = -1;

export type Event =
  | { type: 'key'; key: string }
  | { type: 'select'; name: Instance }
  | { type: 'selectSandbox' }
  | { type: 'selectPort'; index: number }
  | { type: 'tab'; tab: Tab }
  | { type: 'agent'; name: Instance; status: AgentStatus }
  | { type: 'notify' }
  | { type: 'built'; name: Instance }
  | { type: 'focus'; focus: Focus; term?: number }
  | { type: 'tick' };

export const STATIC: State = {
  instances: BASE_INSTANCES,
  selected: 0,
  tab: 'instances',
  vscode: null,
  notified: true,
  unread: 1,
  agents: { web: 'editing', 'web-2': 'testing', 'web-3': 'idle' },
  help: false,
  message: null,
  step: -1,
  terms: [],
  active: 0,
  focus: 'dashboard',
  prompt: null,
  modal: null,
  suspended: null,
  ports: [],
  portSel: 0,
  nextPort: 1,
};

export const INITIAL: State = {
  ...STATIC,
  notified: false,
  unread: 0,
  agents: { web: 'editing', 'web-2': 'testing', 'web-3': 'testing' },
  step: 0,
};

export const TIMELINE: readonly { after: number; event: Event }[] = [
  { after: 700, event: { type: 'agent', name: 'web-3', status: 'idle' } },
  { after: 500, event: { type: 'notify' } },
  { after: 700, event: { type: 'agent', name: 'web-2', status: 'waiting' } },
  { after: 700, event: { type: 'key', key: 'j' } },
  { after: 900, event: { type: 'key', key: 'o' } },
  { after: 1200, event: { type: 'agent', name: 'web-2', status: 'editing' } },
  { after: 800, event: { type: 'agent', name: 'web', status: 'testing' } },
];

const DASHBOARD_KEYS = /^(Arrow(Up|Down|Left|Right)|[jkotqx?1-4[\]:prlsdeb]|Enter|Escape|F12)$/;
const VIEW_KEYS = /^(Arrow(Up|Down)|Page(Up|Down)|[jkgGtq?]|Escape)$/;
const CONFIRM_KEYS = /^([ynq]|Enter|Escape)$/;

export function isHandledKey(s: State, key: string): boolean {
  if (s.suspended) return key !== 'Tab';
  if (s.prompt) return true;
  if (s.modal?.kind === 'confirm') return CONFIRM_KEYS.test(key);
  if (s.help || s.modal) return VIEW_KEYS.test(key);
  if (s.focus === 'terminal') return key !== 'Tab';
  return DASHBOARD_KEYS.test(key) || key === CTRL_BRACKET;
}

export function keycapFor(key: string): string | null {
  if (key === 'ArrowUp' || key === 'k') return 'ArrowUp';
  if (key === 'ArrowDown' || key === 'j') return 'ArrowDown';
  if (key === 'ArrowLeft' || key === 'ArrowRight' || key === 'Tab') return 'Tab';
  if (key === 'Escape' || key === 'F12' || key === CTRL_BRACKET) return 'Escape';
  if ('otx[]?:srlpdegGbyn'.includes(key) && key.length === 1) return key;
  return null;
}

export const selectedInst = (s: State): Inst | undefined => s.instances[s.selected];

export const selectedName = (s: State): Instance | null => selectedInst(s)?.name ?? null;

export const activeTerm = (s: State): Term | undefined => s.terms[s.active];

const findInst = (s: State, name: string): Inst | undefined => s.instances.find((i) => i.name === name);

const branchFor = (s: State, name: Instance): string => {
  const inst = findInst(s, name);
  return inst ? branchOf(inst) : `sandbox/${name}`;
};

export function shell(
  name: Instance,
  line: string,
  branch = name === SANDBOX ? 'main' : `sandbox/${name}`,
): { lines: string[]; clear?: true; exit?: true } {
  const cmd = line.trim().split(/\s+/).join(' ');
  const changed = CHANGED[name];
  switch (cmd) {
    case '':
      return { lines: [] };
    case 'git status':
      return {
        lines: [
          `On branch ${branch}`,
          ...(changed
            ? ['Changes not staged for commit:', `        modified:   ${changed}`]
            : ['nothing to commit, working tree clean']),
        ],
      };
    case 'ls':
      return { lines: ['README.md  node_modules  package.json  src  tests'] };
    case 'pwd':
      return { lines: [`/workspaces/${name}`] };
    case 'whoami':
      return { lines: ['root'] };
    case 'help':
      return { lines: ['this demo shell knows: git status, ls, pwd, whoami, clear, exit'] };
    case 'clear':
      return { lines: [], clear: true };
    case 'exit':
    case 'logout':
      return { lines: ['logout'], exit: true };
  }
  const [first, sub] = cmd.split(' ');
  if (first === 'git') {
    return { lines: [sub ? `git: '${sub}' is not in this demo, try git status` : 'usage: git <command> [<args>]'] };
  }
  return { lines: [`bash: ${first}: command not found`] };
}

function openTerm(s: State): State {
  if (s.tab !== 'instances') return s;
  const inst = selectedInst(s);
  if (!inst) return { ...s, message: 'terminal: select an instance' };
  if (inst.status === 'building') return { ...s, message: `\`${inst.name}\` is still building: no container yet` };
  if (inst.status !== 'running') return { ...s, message: `terminal: \`${inst.name}\` is not running` };
  const name = inst.name;
  const existing = s.terms.findIndex((t) => t.name === name && !t.exited);
  if (existing >= 0) return { ...s, active: existing, focus: 'terminal', message: null };
  const term: Term = { name, lines: [], input: '', exited: false };
  return { ...s, terms: [...s.terms, term], active: s.terms.length, focus: 'terminal', message: null };
}

function closeTerm(s: State): State {
  if (s.terms.length === 0) return s;
  const terms = s.terms.filter((_, i) => i !== s.active);
  const active = Math.min(s.active, Math.max(0, terms.length - 1));
  return { ...s, terms, active, focus: terms.length > 0 ? s.focus : 'dashboard' };
}

function updateTerm(s: State, change: Partial<Term>): State {
  return { ...s, terms: s.terms.map((t, i) => (i === s.active ? { ...t, ...change } : t)) };
}

function terminalKey(s: State, key: string): State {
  if (key === 'Escape' || key === 'F12' || key === CTRL_BRACKET) return { ...s, focus: 'dashboard' };
  const term = activeTerm(s);
  if (!term) return { ...s, focus: 'dashboard' };
  if (term.exited) return key === 'x' ? closeTerm(s) : s;
  if (key === 'Backspace') return term.input ? updateTerm(s, { input: term.input.slice(0, -1) }) : s;
  if (key === 'Enter') {
    const out = shell(term.name, term.input, branchFor(s, term.name));
    const lines = out.clear ? [] : [...term.lines, promptFor(term.name) + term.input, ...out.lines];
    return updateTerm(s, { lines: lines.slice(-(TERM_ROWS - 1)), input: '', exited: Boolean(out.exit) });
  }
  if (isPrintable(key) && term.input.length < INPUT_MAX) return updateTerm(s, { input: term.input + key });
  return s;
}

function switchTab(s: State, tab: Tab): State {
  return { ...s, tab, unread: tab === 'inbox' ? 0 : s.unread, message: null };
}

export function defaultInstanceName(s: State, sandbox: string): string {
  if (!findInst(s, sandbox)) return sandbox;
  for (let n = 2; ; n++) if (!findInst(s, `${sandbox}-${n}`)) return `${sandbox}-${n}`;
}

function withSortedInstances(s: State, instances: Inst[]): State {
  const sorted = [...instances].sort((a, b) => (a.name < b.name ? -1 : a.name > b.name ? 1 : 0));
  const was = selectedName(s);
  let selected = was === null ? SANDBOX_ROW : sorted.findIndex((i) => i.name === was);
  if (selected < 0) selected = Math.min(s.selected, sorted.length - 1);
  return { ...s, instances: sorted, selected };
}

function setRunState(s: State, name: Instance, status: RunState): State {
  const next = withSortedInstances(
    s,
    s.instances.map((i) => (i.name === name ? { ...i, status } : i)),
  );
  const running = status === 'running';
  return {
    ...next,
    agents: { ...s.agents, [name]: running ? 'idle' : 'stopped' },
    terms: running ? s.terms : s.terms.map((t) => (t.name === name ? { ...t, exited: true } : t)),
    ports: s.ports.map((p) => (p.instance === name ? { ...p, state: forwardState(name, status) } : p)),
  };
}

const forwardState = (name: Instance, status: RunState): string =>
  status === 'running' ? 'active' : `error: instance \`${name}\` is not running (devsandbox start ${name})`;

function removeInstance(s: State, name: Instance): State {
  const next = withSortedInstances(
    s,
    s.instances.filter((i) => i.name !== name),
  );
  const ports = s.ports.filter((p) => p.instance !== name);
  return {
    ...next,
    vscode: s.vscode === name ? null : s.vscode,
    terms: s.terms.map((t) => (t.name === name ? { ...t, exited: true } : t)),
    ports,
    portSel: Math.min(s.portSel, Math.max(0, ports.length - 1)),
  };
}

const errorLines = (verb: string, e: string): string[] => [
  `error: ${e}`,
  `logged to /home/you/.local/share/devsandbox/logs/${verb}-1790690400.log`,
];

const noMatch = (name: string) => `no sandbox instance matches \`${name}\` (see \`devsandbox ps -a\`)`;

const stillBuilding = (name: string) => `\`${name}\` is still building`;

const RUN_PID = 48213;

const inFlight = (name: string) => `\`${name}\` is still building (pid ${RUN_PID}): wait for it, or Ctrl-C it`;

const suspend = (s: State, lines: string[]): State => ({ ...s, suspended: { lines } });

const buildFailed = (label: string, name: string | null | undefined, e: string): string =>
  `${label} failed: ${e} (${name ? `b on ${name} opens its` : 'b on its row opens the'} build log)`;

const heldFailed = (label: string, e: string): string => `${label} failed: ${e}`;

function runInstance(s: State, a: Extract<Action, { cmd: 'run' }>): State {
  const label = a.name ? `run ${a.sandbox} --name ${a.name}` : `run ${a.sandbox}`;
  if (a.sandbox !== SANDBOX) return { ...s, message: buildFailed(label, a.name, `unknown sandbox \`${a.sandbox}\``) };
  const name = a.name ?? defaultInstanceName(s, a.sandbox);
  if (findInst(s, name)) {
    return {
      ...s,
      message: buildFailed(
        label,
        a.name,
        `instance \`${name}\` already exists; \`devsandbox start ${name}\` restarts it, \`devsandbox rm ${name}\` frees the name`,
      ),
    };
  }
  const worktree = s.instances.some((i) => !i.worktree);
  const next = withSortedInstances(s, [...s.instances, { name, status: 'building', worktree, uptime: '0s', run: label }]);
  const started = a.name ? `${label}: started` : `${label}: ${name} started`;
  return { ...next, message: `${started} (b opens its build log)` };
}

function built(s: State, name: Instance): State {
  const inst = findInst(s, name);
  if (!inst || inst.status !== 'building') return s;
  const { run, ...done } = inst;
  const next = withSortedInstances(
    s,
    s.instances.map((i) => (i.name === name ? { ...done, status: 'running' as const } : i)),
  );
  return { ...next, agents: { ...s.agents, [name]: 'idle' }, message: `${run ?? `run ${SANDBOX}`}: done` };
}

export const rmBranchQuestion = (branch: string): string =>
  `delete branch \`${branch}\`? it has commits not on its remote`;

export const cancelQuestion = (name: Instance): string => `cancel ${name}'s build?`;

function rmInstance(s: State, name: Instance): State {
  const label = `rm ${name}`;
  const inst = findInst(s, name);
  if (!inst) return { ...s, message: heldFailed(label, noMatch(name)) };
  if (inst.status === 'building') return { ...s, message: heldFailed(label, inFlight(name)) };
  if (inst.worktree) {
    const question = rmBranchQuestion(branchOf(inst));
    return { ...s, modal: { kind: 'confirm', question, action: { type: 'rmBranch', instance: name } }, message: null };
  }
  return { ...removeInstance(s, name), message: `removed ${name}` };
}

function cancelBuild(s: State, name: Instance): State {
  return { ...removeInstance(s, name), message: `cancelling ${name}…` };
}

function confirmKey(s: State, m: Extract<Modal, { kind: 'confirm' }>, key: string): State {
  const yes = key === 'y' || key === 'Enter' ? true : key === 'n' ? false : null;
  if (yes === null && key !== 'Escape' && key !== 'q') return s;
  const closed = { ...s, modal: null };
  const { type, instance } = m.action;
  if (type === 'cancelBuild') return yes ? cancelBuild(closed, instance) : closed;
  if (yes === null) return { ...closed, message: `rm ${instance}: cancelled` };
  return { ...removeInstance(closed, instance), message: `removed ${instance}` };
}

function suspendedKey(s: State): State {
  return s.suspended ? { ...s, suspended: null } : s;
}

const localPort = (f: Forward): number => Number(f.local.slice(f.local.lastIndexOf(':') + 1));

const PREFER_TRIES = 10;

function addForward(s: State, a: Extract<Action, { cmd: 'port' }>): State {
  const onPorts = { ...s, tab: 'ports' as const };
  const inst = findInst(s, a.instance);
  if (!inst) return { ...onPorts, message: noMatch(a.instance) };
  const addr = a.address ?? '127.0.0.1';
  if (!/^\d{1,3}(\.\d{1,3}){3}$/.test(addr)) return { ...onPorts, message: `bad address \`${addr}\`` };
  const taken = new Set(s.ports.map(localPort));
  let host = a.host ?? a.port;
  if (a.host !== null) {
    if (taken.has(host)) return { ...onPorts, message: `port ${host}: address in use` };
  } else {
    while (taken.has(host) && host < a.port + PREFER_TRIES) host++;
    if (taken.has(host)) return { ...onPorts, message: `port ${a.port}: address in use` };
  }
  const service = a.service;
  const target = service ? `${service}:${a.port} (via instance ${inst.name})` : `${inst.name}:${a.port}`;
  let state = forwardState(inst.name, inst.status);
  if (service && service !== SERVICE) state = `error: instance \`${inst.name}\` doesn't use service \`${service}\``;
  const running = inst.status === 'running';
  const process = !service && a.port === 3000 && running ? `node (pid ${devServerPid(inst.name)})` : null;
  const row: Forward = { id: s.nextPort, local: `${addr}:${host}`, target, process, state, conns: 0, instance: inst.name };
  return {
    ...onPorts,
    ports: [...s.ports, row],
    portSel: s.ports.length,
    nextPort: s.nextPort + 1,
    message: `forwarding ${row.local} -> ${service ? `${service}:${a.port}` : target}`,
  };
}

function stopForward(s: State): State {
  const row = s.ports[s.portSel];
  if (!row) return s;
  const ports = s.ports.filter((p) => p.id !== row.id);
  return { ...s, ports, portSel: Math.min(s.portSel, Math.max(0, ports.length - 1)), message: `stopped ${row.local}` };
}

const openPrompt = (s: State, input = ''): State => ({ ...s, prompt: newPrompt(input), message: null });

function names(s: State) {
  return {
    servicesTab: s.tab === 'services',
    sandboxes: [SANDBOX],
    instances: s.instances.map((i) => i.name),
    services: [SERVICE],
  };
}

const notInPreview = (cmd: string) => `${cmd} is not in this preview`;

function runAction(s: State, a: Action): State {
  switch (a.cmd) {
    case 'run':
      return runInstance(s, a);
    case 'rm':
      return rmInstance(s, a.instance);
    case 'stop': {
      const inst = findInst(s, a.instance);
      const label = `stop ${a.instance}`;
      if (!inst) return { ...s, message: heldFailed(label, noMatch(a.instance)) };
      if (inst.status === 'building') return { ...s, message: heldFailed(label, inFlight(inst.name)) };
      return { ...setRunState(s, inst.name, 'exited'), message: `stopped ${inst.name}` };
    }
    case 'start': {
      const inst = findInst(s, a.instance);
      const label = `start ${a.instance}`;
      if (!inst) return { ...s, message: buildFailed(label, a.instance, noMatch(a.instance)) };
      if (inst.status === 'building') return { ...s, message: buildFailed(label, a.instance, stillBuilding(inst.name)) };
      return { ...setRunState(s, inst.name, 'running'), message: `${label}: done` };
    }
    case 'code':
      return findInst(s, a.instance)
        ? { ...s, vscode: a.instance, message: `VS Code opened on ${a.instance}` }
        : { ...s, message: `code: unknown instance \`${a.instance}\`` };
    case 'exec': {
      const inst = findInst(s, a.instance);
      if (!inst) return suspend(s, errorLines('exec', `no sandbox instance matches \`${a.instance}\` (see \`devsandbox ps\`)`));
      if (inst.status !== 'running') {
        return suspend(s, [`Error response from daemon: container devsandbox-${inst.name} is not running`]);
      }
      if (/^(ba|z)?sh$/.test(a.argv[0])) return suspend(s, ['(an interactive shell: press t for one in the dashboard)']);
      return suspend(s, shell(inst.name, a.argv.join(' '), branchOf(inst)).lines);
    }
    case 'port':
      return addForward(s, a);
    case 'rename':
    case 'rebuild':
      return { ...s, message: notInPreview(a.cmd) };
  }
}

function promptKey(s: State, key: string): State {
  const p = s.prompt;
  if (!p) return s;
  switch (key) {
    case 'Escape':
      return { ...s, prompt: null };
    case 'Tab':
      return { ...s, prompt: complete(p, (idx, tokens) => candidatesFor(idx, tokens, names(s))) };
    case 'Backspace':
      return { ...s, prompt: backspace(p) };
    case 'Enter': {
      const parsed = parseLine(p.input);
      if ('error' in parsed) return { ...s, prompt: { ...p, error: parsed.error } };
      return runAction({ ...s, prompt: null }, parsed);
    }
  }
  return isPrintable(key) ? { ...s, prompt: typeChar(p, key) } : s;
}

function openConfig(s: State): State {
  if (s.tab === 'services') {
    const modal: Modal = { kind: 'config', target: 'service', side: 'original', scroll: 0, container: SERVICE_CONTAINER };
    return { ...s, modal, message: null };
  }
  if (s.tab !== 'instances') return s;
  const inst = selectedInst(s) ?? s.instances.find((i) => i.status === 'running');
  const container = inst ? `devsandbox-${inst.name}` : null;
  return { ...s, modal: { kind: 'config', target: 'sandbox', side: 'original', scroll: 0, container }, message: null };
}

export function configLines(m: Extract<Modal, { kind: 'config' }>): readonly string[] {
  if (m.target === 'service') return SERVICE_TABLE;
  return m.side === 'original' ? SANDBOX_ORIGINAL : SANDBOX_RESOLVED;
}

export function inspectLines(s: State, m: Extract<Modal, { kind: 'config' }>): readonly string[] {
  if (!m.container) return ['(no running instance)'];
  if (m.target === 'service') return serviceInspect();
  const name = m.container.replace(/^devsandbox-/, '');
  return instanceInspect(name, findInst(s, name)?.status === 'running');
}

export function configTitle(m: Extract<Modal, { kind: 'config' }>): string {
  const [side, other] = m.side === 'original' ? ['original', 'resolved'] : ['resolved', 'original'];
  const name = m.target === 'service' ? SERVICE : SANDBOX;
  const hash = m.target === 'sandbox' ? ` — ${CONFIG_HASH}` : '';
  return `▶ config: ${name} — ${side} (t: ${other})${hash}`;
}

export const inspectTitle = (m: Extract<Modal, { kind: 'config' }>): string =>
  m.container ? `inspect — ${m.container}` : 'inspect';

export const logsTitle = (name: Instance): string => `logs — devsandbox-${name} (last 50)`;

export const logsFor = (name: Instance): readonly string[] => logLines(name);

export const buildLogTitle = (s: State, name: Instance): string =>
  `build log — ${name}${findInst(s, name)?.status === 'building' ? ' (building)' : ''}`;

export const buildLogFor = (s: State, name: Instance): readonly string[] => {
  const inst = findInst(s, name);
  return buildLogLines(name, inst?.worktree ?? true, inst?.status === 'building');
};

function viewLines(s: State, m: Exclude<Modal, { kind: 'confirm' }>): readonly string[] {
  if (m.kind === 'logs') return logsFor(m.name);
  if (m.kind === 'build') return buildLogFor(s, m.name);
  return configLines(m);
}

function scrolled(scroll: number, lines: number, key: string): number | null {
  const max = Math.max(0, lines - 1);
  switch (key) {
    case 'ArrowUp':
    case 'k':
      return Math.max(0, scroll - 1);
    case 'ArrowDown':
    case 'j':
      return Math.min(max, scroll + 1);
    case 'PageUp':
      return Math.max(0, scroll - 20);
    case 'PageDown':
      return Math.min(max, scroll + 20);
    case 'g':
      return 0;
    case 'G':
      return max;
  }
  return null;
}

function modalKey(s: State, key: string): State {
  const m = s.modal;
  if (!m) return s;
  if (m.kind === 'confirm') return confirmKey(s, m, key);
  if (key === 'Escape' || key === 'q') return { ...s, modal: null };
  if (m.kind === 'config' && key === 't') {
    const next = { ...m, side: m.side === 'original' ? ('resolved' as const) : ('original' as const) };
    return { ...s, modal: { ...next, scroll: Math.min(next.scroll, Math.max(0, configLines(next).length - 1)) } };
  }
  const scroll = scrolled(m.scroll, viewLines(s, m).length, key);
  return scroll === null || scroll === m.scroll ? s : { ...s, modal: { ...m, scroll } };
}

export function pressKey(s: State, key: string): State {
  if (s.suspended) return suspendedKey(s);
  if (s.prompt) return promptKey(s, key);
  if (s.help) {
    return key === 'Escape' || key === '?' || key === 'q' ? { ...s, help: false } : s;
  }
  if (s.modal) return modalKey(s, key);
  if (s.focus === 'terminal') return terminalKey(s, key);
  const i = TABS.indexOf(s.tab);
  const onInstances = s.tab === 'instances';
  const inst = selectedInst(s);
  switch (key) {
    case 'ArrowUp':
    case 'k':
      if (s.tab === 'ports') return { ...s, portSel: Math.max(0, s.portSel - 1), message: null };
      return onInstances ? { ...s, selected: Math.max(Math.min(0, s.selected), s.selected - 1), message: null } : s;
    case 'ArrowDown':
    case 'j':
      if (s.tab === 'ports') return { ...s, portSel: Math.max(0, Math.min(s.ports.length - 1, s.portSel + 1)), message: null };
      return onInstances ? { ...s, selected: Math.min(s.instances.length - 1, s.selected + 1), message: null } : s;
    case 'Tab':
    case 'ArrowRight':
      return switchTab(s, TABS[(i + 1) % TABS.length]);
    case 'ArrowLeft':
      return switchTab(s, TABS[(i - 1 + TABS.length) % TABS.length]);
    case '1':
    case '2':
    case '3':
    case '4':
      return switchTab(s, TABS[Number(key) - 1]);
    case ':':
      return openPrompt(s);
    case 'o':
      if (!onInstances || !inst) return s;
      return { ...s, vscode: inst.name, message: `VS Code opened on ${inst.name}` };
    case 't':
      return openTerm(s);
    case 'x':
      return closeTerm(s);
    case ']':
      return s.terms.length ? { ...s, active: (s.active + 1) % s.terms.length } : s;
    case '[':
      return s.terms.length ? { ...s, active: (s.active + s.terms.length - 1) % s.terms.length } : s;
    case 'F12':
    case CTRL_BRACKET:
      return s.terms.length ? { ...s, focus: 'terminal', message: null } : { ...s, message: 'no terminal open — press t' };
    case 'Enter':
    case 'e':
      return openConfig(s);
    case 'r':
      if (!onInstances) return s;
      return openPrompt(s, inst ? `rename ${inst.name} ` : `run ${SANDBOX} `);
    case 's':
      if (!onInstances || !inst) return s;
      if (inst.status === 'building') return { ...s, message: stillBuilding(inst.name) };
      return inst.status === 'running'
        ? { ...setRunState(s, inst.name, 'exited'), message: `stopped ${inst.name}` }
        : { ...setRunState(s, inst.name, 'running'), message: `start ${inst.name}: done` };
    case 'l':
      return onInstances && inst ? { ...s, modal: { kind: 'logs', name: inst.name, scroll: 0 }, message: null } : s;
    case 'b':
      return onInstances && inst ? { ...s, modal: { kind: 'build', name: inst.name, scroll: 0 }, message: null } : s;
    case 'p':
      if (onInstances) return inst ? openPrompt(s, `port ${inst.name} `) : s;
      if (s.tab === 'services') return openPrompt(s, `port ${s.instances[0]?.name ?? ''} --service ${SERVICE} `);
      return s;
    case 'd':
      if (s.tab === 'ports') return stopForward(s);
      if (!onInstances || !inst) return s;
      if (inst.status === 'building') {
        const action: Confirmed = { type: 'cancelBuild', instance: inst.name };
        return { ...s, modal: { kind: 'confirm', question: cancelQuestion(inst.name), action }, message: null };
      }
      return rmInstance(s, inst.name);
    case 'Escape':
      return s.vscode ? { ...s, vscode: null, message: 'VS Code closed' } : s;
    case '?':
      return { ...s, help: true };
    default:
      return s;
  }
}

const covered = (s: State): boolean => s.help || s.modal !== null || s.prompt !== null || s.suspended !== null;

function apply(s: State, e: Event): State {
  switch (e.type) {
    case 'key':
      return pressKey(s, e.key);
    case 'select': {
      const selected = s.instances.findIndex((i) => i.name === e.name);
      return selected < 0 || covered(s) ? s : { ...s, tab: 'instances', selected, message: null, focus: 'dashboard' };
    }
    case 'selectSandbox':
      return covered(s) ? s : { ...s, tab: 'instances', selected: SANDBOX_ROW, message: null, focus: 'dashboard' };
    case 'selectPort':
      return covered(s) || !s.ports[e.index] ? s : { ...s, tab: 'ports', portSel: e.index, message: null, focus: 'dashboard' };
    case 'tab':
      return covered(s) ? s : { ...switchTab(s, e.tab), focus: 'dashboard' };
    case 'focus': {
      if (covered(s) || (e.focus === 'terminal' && s.terms.length === 0)) return s;
      const active = e.term !== undefined && e.term >= 0 && e.term < s.terms.length ? e.term : s.active;
      return e.focus === s.focus && active === s.active ? s : { ...s, focus: e.focus, active };
    }
    case 'agent':
      return { ...s, agents: { ...s.agents, [e.name]: e.status } };
    case 'notify':
      return s.notified ? s : { ...s, notified: true, unread: s.tab === 'inbox' ? 0 : s.unread + 1 };
    case 'built':
      return built(s, e.name);
    case 'tick':
      return s;
  }
}

export function reduce(s: State, e: Event): State {
  if (e.type === 'tick') {
    const step = TIMELINE[s.step];
    return step ? { ...apply(s, step.event), step: s.step + 1 } : s;
  }
  const user = e.type !== 'agent' && e.type !== 'notify' && e.type !== 'built';
  const next = apply(s, e);
  return user && s.step !== -1 ? { ...next, step: -1 } : next;
}

export const playing = (s: State): boolean => s.step >= 0 && s.step < TIMELINE.length;

export function settled(): State {
  let s = INITIAL;
  while (playing(s)) s = reduce(s, { type: 'tick' });
  return { ...s, message: null, step: -1 };
}

export type HelpMode =
  | 'dashboard'
  | 'terminal'
  | 'exited'
  | 'prompt'
  | 'help'
  | 'logs'
  | 'config'
  | 'confirm-rm'
  | 'confirm-cancel';

export function helpMode(s: State): HelpMode {
  if (s.prompt) return 'prompt';
  if (s.help) return 'help';
  if (s.modal?.kind === 'confirm') return s.modal.action.type === 'rmBranch' ? 'confirm-rm' : 'confirm-cancel';
  if (s.modal) return s.modal.kind === 'build' ? 'logs' : s.modal.kind;
  const term = activeTerm(s);
  return s.focus === 'terminal' && term ? (term.exited ? 'exited' : 'terminal') : 'dashboard';
}

export const termTabLabel = (t: Term, i: number): string => `${i + 1}:${t.name}${t.exited ? ' (exited)' : ''}`;

export const termRows = (t: Term): string[] => (t.exited ? [...t.lines] : [...t.lines, promptFor(t.name) + t.input]);

export interface Span {
  text: string;
  cls?: string;
}
export type Line = Span[];

const sp = (text: string, cls?: string): Span => (cls ? { text, cls } : { text });

const statusCls = (st: RunState) => (st === 'running' ? 'tui-green' : st === 'building' ? 'tui-yellow' : 'tui-red');

export function instanceCells(s: State, i: Inst): Line[] {
  const mail = i.name === NOTIFY_FROM && s.unread > 0 ? [sp(` ✉${s.unread}`, 'tui-mail')] : [];
  return [
    [sp(`  ${i.name}`), ...mail],
    [sp(i.status, statusCls(i.status))],
    [sp(i.uptime)],
    [sp(i.worktree ? `⎇ ${folderOf(i)}` : folderOf(i))],
  ];
}

const running = (s: State) => s.instances.filter((i) => i.status === 'running').length;

export function sandboxCells(s: State): Line[] {
  const up = running(s);
  const stats = `${up}/${s.instances.length} running`;
  return [
    [sp(`▾ ${SANDBOX}`, 'tui-accent')],
    [sp(stats, up > 0 ? 'tui-green' : s.instances.length === 0 ? 'tui-dim' : undefined)],
    [],
    [sp('image node:22', 'tui-source'), sp(' '), sp('../web', 'tui-dim')],
  ];
}

export function totalsLine(s: State): string {
  const up = running(s);
  return `1 sandbox · ${up} running / ${s.instances.length - up} stopped · 1 service container · docker 27.3.1`;
}

export const usedBy = (s: State): string => s.instances.map((i) => i.name).join(',') || '-';

const kv = (k: string, v: string, cls?: string): Span[] => [sp(`${k}: `, 'tui-dim'), sp(v, cls)];

export function detailLines(s: State): Line[] {
  const i = selectedInst(s);
  if (!i) {
    const up = running(s);
    return [
      [...kv('source', 'image node:22'), sp('   '), ...kv('folder', '../web')],
      [...kv('services', SERVICE), sp('   '), ...kv('extends', 'agent')],
      kv('config hash', CONFIG_HASH),
      kv('instances', `${s.instances.length} (${up} running)`),
    ];
  }
  const agents = i.status === 'running' ? kv('agents', '1', 'tui-blue') : kv('agents', '-', 'tui-dim');
  return [
    kv('container', `devsandbox-${i.name}`),
    kv('workspace', `/workspaces/${i.name}`),
    agents,
    i.worktree ? [...kv('base', '../web'), sp('   '), ...kv('worktree', folderOf(i))] : kv('base folder', '../web'),
  ];
}

export function portCells(f: Forward): Line[] {
  const stateCls = f.state === 'active' ? 'tui-green' : f.state.startsWith('error') ? 'tui-red' : 'tui-yellow';
  return [[sp(f.local)], [sp(f.target)], [sp(f.process ?? '-')], [sp(f.state, stateCls)], [sp(String(f.conns))]];
}

export function tomlSpans(line: string): Line {
  const t = line.trimStart();
  if (t.startsWith('#')) return [sp(line, 'tui-dim')];
  if (t.startsWith('[')) return [sp(line, 'tui-accent')];
  const eq = line.indexOf('=');
  return eq < 0 ? [sp(line)] : [sp(line.slice(0, eq + 1), 'tui-green'), sp(line.slice(eq + 1))];
}

export function jsonSpans(line: string): Line {
  const t = line.trim();
  if (t && /^[[\]{},]+$/.test(t)) return [sp(line, 'tui-dim')];
  const colon = line.indexOf(':');
  return line.trimStart().startsWith('"') && colon >= 0
    ? [sp(line.slice(0, colon + 1), 'tui-green'), sp(line.slice(colon + 1))]
    : [sp(line)];
}

export const stopStartHint = (s: State): 'stop' | 'start' => (selectedInst(s)?.status === 'exited' ? 'start' : 'stop');

export const runRenameHint = (s: State): 'run' | 'rename' => (selectedInst(s) ? 'rename' : 'run');

export const removeHint = (s: State): 'rm' | 'cancel' => (selectedInst(s)?.status === 'building' ? 'cancel' : 'rm');

export function suspendedLines(sus: Suspended): string[] {
  return [...sus.lines];
}

export function hintFor(s: State, pageFocus: boolean): { kind: 'message' | 'hint'; text: string } {
  if (s.message && !s.prompt && !s.suspended) return { kind: 'message', text: s.message };
  let keys = '? FOR KEYS · TAB LEAVES';
  if (s.suspended) keys = 'ANY KEY RETURNS';
  else if (s.prompt) keys = 'TAB COMPLETES · ESC CANCELS';
  else if (s.modal?.kind === 'confirm') keys = 'Y OR N ANSWERS';
  else if (s.help || s.modal) keys = 'ESC CLOSES · TAB LEAVES';
  else if (s.focus === 'terminal') keys = 'ESC TO DASHBOARD · TAB LEAVES';
  return { kind: 'hint', text: pageFocus ? keys : 'CLICK TO TRY IT' };
}

export function describe(prev: State, next: State): string | null {
  if (next.help !== prev.help) return next.help ? 'Help open. Escape or ? closes it.' : 'Help closed';
  if (next.suspended !== prev.suspended) {
    if (!next.suspended) return 'Back to the dashboard';
    return `${suspendedLines(next.suspended).join('. ')}. Press any key to return.`;
  }
  if (next.prompt !== prev.prompt) {
    const p = next.prompt;
    if (!p) return next.message ?? 'Prompt closed';
    if (!prev.prompt) {
      return `Command prompt${p.input ? `: ${p.input}` : ''}. Tab completes, Enter runs, Escape cancels.`;
    }
    if (p.error && p.error !== prev.prompt.error) return p.error;
    if (p.completion && p.completion !== prev.prompt.completion) return p.input;
    return null;
  }
  if (next.modal?.kind !== prev.modal?.kind) {
    const m = next.modal;
    if (!m) return next.message ?? 'Closed';
    if (m.kind === 'confirm') {
      const answers =
        m.action.type === 'rmBranch' ? 'y or Enter yes, n no, Escape cancels.' : 'y or Enter yes, n or Escape no.';
      return `${m.question} ${answers}`;
    }
    if (m.kind === 'build') return `${buildLogTitle(next, m.name)}. Escape closes.`;
    return m.kind === 'logs'
      ? `${logsTitle(m.name)}. Escape closes.`
      : `Config explorer for ${m.target === 'service' ? SERVICE : SANDBOX}, ${m.side}. t toggles, Escape closes.`;
  }
  if (next.modal?.kind === 'config' && prev.modal?.kind === 'config' && next.modal.side !== prev.modal.side) {
    return `Showing ${next.modal.side}`;
  }
  if (next.message && next.message !== prev.message) return next.message;
  const term = activeTerm(next);
  if (next.terms.length < prev.terms.length) return next.terms.length ? 'Terminal closed' : 'Terminal closed, none left';
  if (next.focus !== prev.focus) {
    return next.focus === 'terminal' && term
      ? `Terminal ${next.active + 1} on ${term.name} focused, keys go to the shell. Escape returns to the dashboard.`
      : 'Dashboard focused';
  }
  if (term && next.active !== prev.active) return `Terminal ${next.active + 1} on ${term.name}`;
  const was = activeTerm(prev);
  if (term && was && term !== was && term.lines !== was.lines) {
    if (term.exited) return 'Shell exited. x closes the terminal.';
    if (term.lines.length === 0) return 'Screen cleared';
    const prompt = promptFor(term.name);
    let at = term.lines.length - 1;
    while (at >= 0 && !term.lines[at].startsWith(prompt)) at--;
    const output = term.lines.slice(at + 1).join('. ');
    return output || null;
  }
  if (next.tab !== prev.tab) {
    const read = prev.unread > 0 && next.unread === 0 ? ', notifications marked read' : '';
    return `${TAB_LABEL[next.tab]} tab${read}`;
  }
  if (next.selected !== prev.selected) return `${selectedName(next) ?? `sandbox ${SANDBOX}`} selected`;
  if (next.portSel !== prev.portSel && next.ports[next.portSel]) return `${next.ports[next.portSel].local} selected`;
  return null;
}
