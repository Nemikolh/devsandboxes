// Which device a browser's cookie belongs to: `webDevices.verify`, its answer cached per token
// until the daemon says the devices changed (`changed`). The event streams and terminals open
// under a token are tracked, so a revoked device's are closed at once, not at their next request.
// A verify that fails (no daemon) throws: an unreachable daemon is not an unpaired browser; a
// re-check of an open stream or terminal that fails is tried again every `RECHECK_MS` while it
// stays open, so a revocation the daemon couldn't confirm still closes it.
// Anyone on the network can send cookies, so only one shaped like a device token reaches the
// daemon, at most `MAX_VERIFIES_PER_ADDRESS` at once per address, and only devices are cached.

export type Verify = (token: string) => Promise<string | null>;

export interface Verified {
  device: string | null;
  generation: number;
}

export class TooManyVerifies extends Error {}

export const MAX_CACHED = 1000;
export const MAX_VERIFIES_PER_ADDRESS = 4;
export const RECHECK_MS = 5000;
const DEVICE_TOKEN = /^[0-9a-f]{64}$/;

interface Entry {
  answer: Promise<string | null>;
  generation: number;
}

export class Devices {
  readonly #verify: Verify;
  #cache = new Map<string, Entry>();
  #open = new Map<string, Set<() => void>>();
  #inFlight = new Map<string, number>();
  #generation = 0;

  constructor(verify: Verify) {
    this.#verify = verify;
  }

  async device(token: string | undefined, address: string): Promise<Verified> {
    const generation = this.#generation;
    if (token === undefined || !DEVICE_TOKEN.test(token)) return { device: null, generation };
    const cached = this.#cache.get(token);
    if (cached) {
      this.#cache.delete(token);
      this.#cache.set(token, cached);
      return { device: await cached.answer, generation: cached.generation };
    }
    const flying = this.#inFlight.get(address) ?? 0;
    if (flying >= MAX_VERIFIES_PER_ADDRESS) throw new TooManyVerifies('too many device checks from this address at once');
    this.#inFlight.set(address, flying + 1);
    const entry: Entry = { answer: Promise.resolve(token).then(this.#verify), generation };
    if (this.#cache.size >= MAX_CACHED) this.#cache.delete(this.#cache.keys().next().value!);
    this.#cache.set(token, entry);
    const forget = () => {
      if (this.#cache.get(token) === entry) this.#cache.delete(token);
    };
    try {
      const device = await entry.answer;
      if (device === null) forget();
      return { device, generation };
    } catch (e) {
      forget();
      throw e;
    } finally {
      const left = (this.#inFlight.get(address) ?? 1) - 1;
      if (left > 0) this.#inFlight.set(address, left);
      else this.#inFlight.delete(address);
    }
  }

  track(token: string, verified: number, close: () => void): () => void {
    let closers = this.#open.get(token);
    if (!closers) this.#open.set(token, (closers = new Set()));
    closers.add(close);
    const untrack = () => {
      closers.delete(close);
      if (closers.size === 0 && this.#open.get(token) === closers) this.#open.delete(token);
    };
    if (verified !== this.#generation) void this.#recheck(token);
    return untrack;
  }

  async changed(): Promise<void> {
    this.#generation++;
    this.#cache.clear();
    await Promise.all([...this.#open.keys()].map((token) => this.#recheck(token)));
  }

  async #recheck(token: string): Promise<void> {
    let device: string | null;
    try {
      device = await this.#verify(token);
    } catch {
      const again = setTimeout(() => {
        if (this.#open.has(token)) void this.#recheck(token);
      }, RECHECK_MS);
      again.unref?.();
      return;
    }
    if (device !== null) return;
    const closers = this.#open.get(token);
    this.#open.delete(token);
    for (const close of closers ?? []) close();
  }
}

const SYSTEMS: Array<[RegExp, string]> = [
  [/iPhone|iPod/, 'iPhone'],
  [/iPad/, 'iPad'],
  [/Android/, 'Android'],
  [/Windows/, 'Windows'],
  [/CrOS/, 'ChromeOS'],
  [/Macintosh|Mac OS X/, 'Mac'],
  [/Linux/, 'Linux'],
];

const BROWSERS: Array<[RegExp, string]> = [
  [/Edg(?:e|A|iOS)?\//, 'Edge'],
  [/OPR\/|Opera/, 'Opera'],
  [/SamsungBrowser\//, 'Samsung Internet'],
  [/Firefox\/|FxiOS\//, 'Firefox'],
  [/Chrome\/|CriOS\//, 'Chrome'],
  [/Safari\//, 'Safari'],
];

export function deviceName(ua: string | undefined): string {
  const find = (table: Array<[RegExp, string]>) => table.find(([re]) => re.test(ua ?? ''))?.[1];
  const parts = [find(SYSTEMS), find(BROWSERS)].filter((p) => p !== undefined);
  return parts.length > 0 ? parts.join(' · ') : 'Browser';
}
