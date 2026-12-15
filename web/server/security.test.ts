import { describe, expect, it } from 'vitest';
import { clearPairCookie, cookie, deviceCookie, hostAllowed, pairCookie, parsePairCookie, sameOrigin } from './security.ts';

describe('hostAllowed', () => {
  const own = new Set(['192.168.0.237', '[fe80::1]']);

  it("admits loopback names and this machine's own addresses, on any port", () => {
    for (const host of ['127.0.0.1:7690', 'localhost:5173', 'LOCALHOST', '[::1]:7690', '192.168.0.237:7690', '[FE80::1]:7690']) {
      expect(hostAllowed(host, own), host).toBe(true);
    }
  });

  it('refuses every other name, so a rebound DNS name gets nothing', () => {
    for (const host of [undefined, '', 'evil.example:7690', '127.0.0.1.evil.example', '0.0.0.0:7690', '[::2]:1', '192.168.0.238']) {
      expect(hostAllowed(host, own), String(host)).toBe(false);
    }
  });
});

describe('sameOrigin', () => {
  it('wants the exact origin of the host the request came to', () => {
    expect(sameOrigin('http://127.0.0.1:7690', '127.0.0.1:7690')).toBe(true);
    expect(sameOrigin('http://localhost:5173', '127.0.0.1:7690')).toBe(false);
    expect(sameOrigin('http://127.0.0.1:7691', '127.0.0.1:7690')).toBe(false);
    expect(sameOrigin(undefined, '127.0.0.1:7690')).toBe(false);
  });
});

describe('cookie', () => {
  it('finds one cookie among several', () => {
    expect(cookie('a=1; devsandbox_web=tok; b=2', 'devsandbox_web')).toBe('tok');
    expect(cookie('a=1', 'devsandbox_web')).toBeUndefined();
    expect(cookie(undefined, 'devsandbox_web')).toBeUndefined();
  });
});

describe('the door cookies', () => {
  it('keeps the device cookie as long as browsers allow, and the pair cookie to /api/pair for 5 minutes', () => {
    expect(deviceCookie('tok')).toBe('devsandbox_web=tok; HttpOnly; SameSite=Strict; Path=/; Max-Age=34560000');
    expect(pairCookie('P-1', 'sec')).toBe('devsandbox_pair=P-1.sec; HttpOnly; SameSite=Strict; Path=/api/pair; Max-Age=300');
    expect(clearPairCookie()).toBe('devsandbox_pair=; HttpOnly; SameSite=Strict; Path=/api/pair; Max-Age=0');
  });

  it('splits the pair cookie at its first dot, and refuses a part missing', () => {
    expect(parsePairCookie('P-1.a.b')).toEqual({ id: 'P-1', secret: 'a.b' });
    for (const bad of [undefined, '', 'P-1', '.sec', 'P-1.']) expect(parsePairCookie(bad), String(bad)).toBeNull();
  });
});
