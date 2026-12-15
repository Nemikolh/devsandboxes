// Where a scroll goes, as a mouse wheel's would in a desktop terminal: to the program when it reads
// the mouse (wheel reports) or runs full screen (xterm.js turns the wheel into arrow keys), else to
// the shell's scrollback, whole steps at a time with the remainder carried to the next move.
// A program gets one line-mode wheel event per step: xterm.js damps pixel deltas under 50px to 30%
// and sends one report per event, so the finger's own pixels would crawl.

export type ScrollRoute = 'program' | 'scrollback';

export const SPEED: Record<ScrollRoute, number> = { program: 2, scrollback: 1.5 };

export function scrollRoute(mouseTracking: string, buffer: 'normal' | 'alternate'): ScrollRoute {
  return mouseTracking !== 'none' || buffer === 'alternate' ? 'program' : 'scrollback';
}

export function scrollSteps(
  route: ScrollRoute,
  carried: number,
  deltaY: number,
  cellHeight: number,
): { steps: number; carried: number } {
  if (cellHeight <= 0) return { steps: 0, carried };
  const total = carried + deltaY * SPEED[route];
  const steps = Math.trunc(total / cellHeight);
  return { steps, carried: total - steps * cellHeight };
}
