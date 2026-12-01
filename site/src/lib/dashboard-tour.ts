/**
 * The docs dashboard tour (`/docs/dashboard`): which mini dashboard state and
 * which parts of it each scroll section shows. A scene is a replay of input
 * from one base state through the real state machine (`reduce` in
 * `mini-tui.ts`), so a preset can never be a state the widget couldn't reach
 * by hand. The DOM side is `scripts/dashboard-tour.ts`.
 *
 * Pure and DOM-free, like `mini-tui.ts`.
 */

import { type Event, reduce, type State, STATIC } from './mini-tui';

export const REGIONS = [
  'tabs',
  'instances',
  'detail',
  'services',
  'ports',
  'inbox',
  'terminal',
  'prompt',
  'hints',
  'help',
  'logs',
  'config',
  'confirm',
  'suspended',
  'status',
] as const;
export type Region = (typeof REGIONS)[number];

export interface Scene {
  input: readonly (string | Event)[];
  regions: readonly Region[];
}

export const TOUR_BASE: State = STATIC;

const typed = (text: string): string[] => [...text];

export const SCENES = {
  instances: { input: ['j'], regions: ['instances', 'detail'] },
  config: { input: ['Enter'], regions: ['config'] },
  run: { input: [{ type: 'selectSandbox' }, 'r'], regions: ['instances', 'prompt'] },
  terminal: { input: ['t', ...typed('git status'), 'Enter'], regions: ['terminal'] },
  ports: { input: ['p', ...typed('3000'), 'Enter'], regions: ['tabs', 'ports'] },
  vscode: { input: ['o'], regions: ['instances', 'status'] },
  inbox: { input: ['4'], regions: ['tabs', 'inbox'] },
  prompt: { input: [':', ...typed('rm '), 'Tab'], regions: ['prompt'] },
} as const satisfies Record<string, Scene>;

export type SceneId = keyof typeof SCENES;

export const isSceneId = (id: string): id is SceneId => Object.hasOwn(SCENES, id);

const toEvent = (i: string | Event): Event => (typeof i === 'string' ? { type: 'key', key: i } : i);

export function sceneState(id: SceneId): State {
  return SCENES[id].input.map(toEvent).reduce(reduce, TOUR_BASE);
}

export function activeSection(prev: number, crossing: readonly boolean[]): number {
  const i = crossing.indexOf(true);
  return i >= 0 ? i : prev;
}
