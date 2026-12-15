// One-time pairing codes for the QR a phone scans: each lets one browser in once, within
// `PAIRING_TTL_MS`, so a photo of the screen later is worth nothing.

import { randomBytes } from 'node:crypto';

export const PAIRING_TTL_MS = 10 * 60_000;

export class Pairings {
  #codes = new Map<string, number>();

  mint(now = Date.now()): { code: string; expires: number } {
    this.#forget(now);
    const code = randomBytes(16).toString('base64url');
    const expires = now + PAIRING_TTL_MS;
    this.#codes.set(code, expires);
    return { code, expires };
  }

  redeem(code: string | null, now = Date.now()): boolean {
    this.#forget(now);
    if (code === null || !this.#codes.has(code)) return false;
    this.#codes.delete(code);
    return true;
  }

  #forget(now: number): void {
    for (const [code, expires] of this.#codes) if (expires <= now) this.#codes.delete(code);
  }
}
