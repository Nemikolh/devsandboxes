import { describe, expect, it } from 'vitest';
import { visibleBox } from './viewport.ts';

describe('visibleBox', () => {
  it('follows the visible part of the window, which the on-screen keyboard shrinks and scrolls', () => {
    expect(visibleBox({ offsetTop: 120.4, height: 402.6 })).toEqual({ top: 120, height: 403 });
  });

  it('gives nothing without a visual viewport, so the panel keeps filling the window', () => {
    expect([visibleBox(null), visibleBox(undefined)]).toEqual([null, null]);
  });
});
