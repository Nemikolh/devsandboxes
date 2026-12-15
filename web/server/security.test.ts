import { describe, expect, it } from 'vitest';
import { cookie, hostAllowed, sameOrigin, tokenMatches } from './security.ts';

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

describe('tokenMatches', () => {
  it('compares whole tokens only', () => {
    expect(tokenMatches('abc', 'abc')).toBe(true);
    expect(tokenMatches('ab', 'abc')).toBe(false);
    expect(tokenMatches(undefined, 'abc')).toBe(false);
  });
});
