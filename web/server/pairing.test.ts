import { describe, expect, it } from 'vitest';
import { PAIRING_TTL_MS, Pairings } from './pairing.ts';

describe('Pairings', () => {
  it('lets a code in once', () => {
    const pairings = new Pairings();
    const { code } = pairings.mint(0);
    expect([pairings.redeem(code, 1), pairings.redeem(code, 2)]).toEqual([true, false]);
  });

  it('refuses a code past its expiry, an unknown one and none', () => {
    const pairings = new Pairings();
    const { code, expires } = pairings.mint(0);
    expect(expires).toBe(PAIRING_TTL_MS);
    expect(pairings.redeem(code, PAIRING_TTL_MS)).toBe(false);
    expect([pairings.redeem('nope', 0), pairings.redeem(null, 0)]).toEqual([false, false]);
  });

  it('mints a new code each time', () => {
    const pairings = new Pairings();
    expect(pairings.mint(0).code).not.toBe(pairings.mint(0).code);
  });
});
