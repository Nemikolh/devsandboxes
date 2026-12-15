import { describe, expect, it, vi } from 'vitest';
import { deviceName, Devices, MAX_CACHED, MAX_VERIFIES_PER_ADDRESS, RECHECK_MS, TooManyVerifies } from './devices.ts';

describe('deviceName', () => {
  it('names the system and the browser from the User-Agent', () => {
    const cases: Array<[string, string]> = [
      ['Mozilla/5.0 (iPhone; CPU iPhone OS 18_1 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.1 Mobile/15E148 Safari/604.1', 'iPhone · Safari'],
      ['Mozilla/5.0 (iPad; CPU OS 17_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.0 Mobile/15E148 Safari/604.1', 'iPad · Safari'],
      ['Mozilla/5.0 (iPhone; CPU iPhone OS 18_1 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) CriOS/131.0.6778.73 Mobile/15E148 Safari/604.1', 'iPhone · Chrome'],
      ['Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Mobile Safari/537.36', 'Android · Chrome'],
      ['Mozilla/5.0 (Linux; Android 14; SM-S918B) AppleWebKit/537.36 (KHTML, like Gecko) SamsungBrowser/26.0 Chrome/122.0.0.0 Mobile Safari/537.36', 'Android · Samsung Internet'],
      ['Mozilla/5.0 (Macintosh; Intel Mac OS X 14.5; rv:133.0) Gecko/20100101 Firefox/133.0', 'Mac · Firefox'],
      ['Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.1 Safari/605.1.15', 'Mac · Safari'],
      ['Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36 Edg/131.0.0.0', 'Windows · Edge'],
      ['Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36', 'Linux · Chrome'],
      ['Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36 OPR/115.0.0.0', 'Linux · Opera'],
      ['curl/8.7.1', 'Browser'],
      ['', 'Browser'],
    ];
    for (const [ua, name] of cases) expect(deviceName(ua), ua).toBe(name);
    expect(deviceName(undefined)).toBe('Browser');
  });
});

describe('Devices', () => {
  const A = 'a'.repeat(64);
  const B = 'b'.repeat(64);
  const IP = '192.168.1.23';

  function devices(known: Map<string, string>) {
    const asked: string[] = [];
    let down = false;
    const held: Array<() => void> = [];
    let hold = false;
    const d = new Devices(async (token) => {
      asked.push(token);
      if (hold) await new Promise<void>((resolve) => held.push(resolve));
      if (down) throw new Error('no daemon');
      return known.get(token) ?? null;
    });
    return {
      d,
      asked,
      setDown: (v: boolean) => (down = v),
      setHold: (v: boolean) => (hold = v),
      release: () => held.splice(0).forEach((r) => r()),
    };
  }
  const device = async (d: Devices, token: string | undefined) => (await d.device(token, IP)).device;

  it('asks the daemon once per device token until the devices change', async () => {
    const { d, asked } = devices(new Map([[A, 'D-1']]));
    expect(await Promise.all([device(d, A), device(d, A)])).toEqual(['D-1', 'D-1']);
    expect(await device(d, undefined)).toBeNull();
    expect(asked).toEqual([A]);
    await d.changed();
    await device(d, A);
    expect(asked).toEqual([A, A]);
  });

  it("doesn't ask the daemon about a cookie not shaped like a device token", async () => {
    const { d, asked } = devices(new Map());
    for (const junk of ['nope', 'A'.repeat(64), 'a'.repeat(63), 'a'.repeat(65), `${'a'.repeat(63)}g`]) {
      expect(await device(d, junk), junk).toBeNull();
    }
    expect(asked).toEqual([]);
  });

  it('caches devices only, so unknown tokens never push one out', async () => {
    const { d, asked } = devices(new Map([[A, 'D-1']]));
    await device(d, A);
    for (let i = 0; i < MAX_CACHED + 5; i++) expect(await device(d, i.toString(16).padStart(64, '0'))).toBeNull();
    await device(d, B);
    await device(d, B);
    asked.length = 0;
    expect(await device(d, A)).toBe('D-1');
    expect(asked).toEqual([]);
  });

  it('evicts the least recently used device when full', async () => {
    const tokens = Array.from({ length: MAX_CACHED + 1 }, (_, i) => i.toString(16).padStart(64, '0'));
    const { d, asked } = devices(new Map(tokens.map((t, i) => [t, `D-${i}`])));
    for (const t of tokens.slice(0, MAX_CACHED)) await device(d, t);
    await device(d, tokens[0]);
    await device(d, tokens[MAX_CACHED]);
    asked.length = 0;
    await device(d, tokens[0]);
    await device(d, tokens[1]);
    expect(asked).toEqual([tokens[1]]);
  });

  it(`lets one address have at most ${MAX_VERIFIES_PER_ADDRESS} verifies in flight`, async () => {
    const { d, setHold, release } = devices(new Map());
    setHold(true);
    const tokens = Array.from({ length: MAX_VERIFIES_PER_ADDRESS }, (_, i) => i.toString(16).padStart(64, '0'));
    const flying = tokens.map((t) => d.device(t, IP));
    await expect(d.device(B, IP)).rejects.toBeInstanceOf(TooManyVerifies);
    const other = d.device(B, '192.168.1.24');
    const same = d.device(tokens[0], IP);
    setHold(false);
    release();
    await Promise.all([...flying, other, same]);
    expect(await device(d, B)).toBeNull();
  });

  it("throws when the daemon can't be asked, and asks again next time", async () => {
    const { d, setDown } = devices(new Map([[A, 'D-1']]));
    setDown(true);
    await expect(d.device(A, IP)).rejects.toThrow('no daemon');
    setDown(false);
    expect(await device(d, A)).toBe('D-1');
  });

  it("closes what a revoked device has open, and keeps the rest", async () => {
    const known = new Map([[A, 'D-1'], [B, 'D-2']]);
    const { d } = devices(known);
    const closed: string[] = [];
    const { generation } = await d.device(A, IP);
    d.track(A, generation, () => closed.push('a1'));
    d.track(A, generation, () => closed.push('a2'));
    const untrack = d.track(B, generation, () => closed.push('b'));
    known.delete(A);
    await d.changed();
    expect(closed).toEqual(['a1', 'a2']);
    untrack();
    known.delete(B);
    await d.changed();
    expect(closed).toEqual(['a1', 'a2']);
  });

  it('closes what opens after a revocation it was verified before', async () => {
    const known = new Map([[A, 'D-1'], [B, 'D-2']]);
    const { d } = devices(known);
    const [a, b] = [await d.device(A, IP), await d.device(B, IP)];
    known.delete(A);
    await d.changed();
    const closed: string[] = [];
    d.track(A, a.generation, () => closed.push('a'));
    d.track(B, b.generation, () => closed.push('b'));
    await vi.waitFor(() => expect(closed).toEqual(['a']));
  });

  it("keeps streams open while the daemon can't say, and closes them once it says revoked", async () => {
    vi.useFakeTimers();
    try {
      const known = new Map([[A, 'D-1']]);
      const { d, setDown } = devices(known);
      const closed: string[] = [];
      d.track(A, (await d.device(A, IP)).generation, () => closed.push('a'));
      setDown(true);
      known.delete(A);
      await d.changed();
      expect(closed).toEqual([]);
      await vi.advanceTimersByTimeAsync(RECHECK_MS);
      expect(closed).toEqual([]);
      setDown(false);
      await vi.advanceTimersByTimeAsync(RECHECK_MS);
      expect(closed).toEqual(['a']);
    } finally {
      vi.useRealTimers();
    }
  });

  it('counts a verify that throws at once as ended', async () => {
    const d = new Devices(() => {
      throw new Error('no daemon');
    });
    for (let i = 0; i <= MAX_VERIFIES_PER_ADDRESS; i++) await expect(d.device(A, IP)).rejects.toThrow('no daemon');
  });
});
