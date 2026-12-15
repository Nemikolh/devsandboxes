// The keys a phone's keyboard lacks, as the bytes a terminal sends for them. Arrows follow the
// application's cursor-key mode (DECCKM: `ESC O A` once a full-screen program asks, else
// `ESC [ A`), as a real keyboard's do. Ctrl is sticky: it applies to the next key typed.

export const BAR_KEYS = ['esc', 'tab', 'shift-tab', 'ctrl', 'left', 'up', 'down', 'right', 'pgup', 'pgdn'] as const;
export type BarKey = (typeof BAR_KEYS)[number];

export const BAR_LABELS: Record<BarKey, string> = {
  esc: 'esc',
  tab: '⇥',
  'shift-tab': '⇧⇥',
  ctrl: 'ctrl',
  left: '←',
  up: '↑',
  down: '↓',
  right: '→',
  pgup: 'pg↑',
  pgdn: 'pg↓',
};

const ARROWS: Partial<Record<BarKey, string>> = { up: 'A', down: 'B', right: 'C', left: 'D' };

export function keySequence(key: Exclude<BarKey, 'ctrl'>, applicationCursor: boolean): string {
  const arrow = ARROWS[key];
  if (arrow) return `\x1b${applicationCursor ? 'O' : '['}${arrow}`;
  switch (key) {
    case 'esc':
      return '\x1b';
    case 'tab':
      return '\t';
    case 'shift-tab':
      return '\x1b[Z';
    case 'pgup':
      return '\x1b[5~';
    case 'pgdn':
      return '\x1b[6~';
  }
  return '';
}

export function withCtrl(data: string): string {
  if (data.length !== 1) return data;
  const code = data.toUpperCase().charCodeAt(0);
  if (code >= 0x40 && code <= 0x5f) return String.fromCharCode(code & 0x1f);
  if (data === ' ') return '\x00';
  if (data === '?') return '\x7f';
  return data;
}
