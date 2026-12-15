import { describe, expect, it } from 'vitest';
import { decayed, smoothedVelocity } from './touchScroll.ts';

describe('decayed', () => {
  it('slows a flick by the same amount per elapsed time, whatever the frame rate', () => {
    const oneLongFrame = decayed(2, 32);
    const twoFrames = decayed(decayed(2, 16), 16);
    expect(oneLongFrame).toBeCloseTo(twoFrames, 10);
    expect(Math.abs(oneLongFrame)).toBeLessThan(2);
    expect(Math.sign(decayed(-2, 16))).toBe(-1);
  });

  it('stops a flick once it is slower than a crawl', () => {
    expect(decayed(0.02, 16)).toBe(0);
    let v = 3;
    let frames = 0;
    while (v !== 0 && frames < 1000) {
      v = decayed(v, 16);
      frames++;
    }
    expect(frames).toBeLessThan(200);
  });
});

describe('smoothedVelocity', () => {
  it('follows the finger, weighting the latest move most', () => {
    expect(smoothedVelocity(0, 16, 16)).toBeCloseTo(0.8);
    expect(smoothedVelocity(1, 16, 16)).toBeCloseTo(1);
  });

  it('ignores a move with no elapsed time', () => {
    expect(smoothedVelocity(0.5, 10, 0)).toBe(0.5);
  });
});
