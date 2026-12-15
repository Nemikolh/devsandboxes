import { describe, expect, it } from 'vitest';
import { mintSessionId, SESSION_ID } from './session.ts';

describe('mintSessionId', () => {
  it('mints the shape devsandbox exec --session takes, sorting by start time', () => {
    const id = mintSessionId(1_797_262_784_123, 0.5);
    expect(id).toBe('1797262784-8000');
    expect(SESSION_ID.test(id)).toBe(true);
    expect(mintSessionId(9_999_000, 0.99) < mintSessionId(10_000_000, 0)).toBe(true);
    expect(SESSION_ID.test(mintSessionId(0, 0.99999))).toBe(true);
  });
});
