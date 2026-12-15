import { describe, expect, it } from 'vitest';
import { scrollRoute, scrollSteps, SPEED } from './scrollRoute.ts';

describe('scrollRoute', () => {
  it("sends the scroll to a program that reads the mouse or runs full screen, else to the shell's scrollback", () => {
    expect(scrollRoute('vt200', 'normal')).toBe('program');
    expect(scrollRoute('none', 'alternate')).toBe('program');
    expect(scrollRoute('any', 'alternate')).toBe('program');
    expect(scrollRoute('none', 'normal')).toBe('scrollback');
  });
});

describe('scrollSteps', () => {
  it('moves faster than the finger: two program steps, one and a half scrollback lines per line dragged', () => {
    expect(scrollSteps('program', 0, 170, 17).steps).toBe(10 * SPEED.program);
    expect(scrollSteps('scrollback', 0, 170, 17).steps).toBe(15);
    expect([SPEED.program, SPEED.scrollback]).toEqual([2, 1.5]);
  });

  it('carries the rest, so slow drags still add up', () => {
    let carried = 0;
    let total = 0;
    for (let i = 0; i < 10; i++) {
      const step = scrollSteps('scrollback', carried, 5, 17);
      carried = step.carried;
      total += step.steps;
    }
    expect(total).toBe(Math.trunc((10 * 5 * SPEED.scrollback) / 17));
  });

  it('goes both ways, back towards older output with a negative distance', () => {
    expect(scrollSteps('program', 0, -17, 17)).toEqual({ steps: -2, carried: 0 });
    expect(scrollSteps('scrollback', 0, -20, 17)).toEqual({ steps: -1, carried: -13 });
  });

  it('scrolls nothing before the cell size is known', () => {
    expect(scrollSteps('program', 3, 100, 0)).toEqual({ steps: 0, carried: 3 });
  });
});
