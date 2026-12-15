import { mkdtempSync, mkdirSync, writeFileSync } from 'node:fs';
import { createServer } from 'node:http';
import type { AddressInfo } from 'node:net';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { describe, expect, it } from 'vitest';
import { assets, inside } from './assets.ts';

describe('inside', () => {
  it('resolves paths under the root and refuses any that climb out', () => {
    expect(inside('/srv/dist', '/assets/app.js')).toBe('/srv/dist/assets/app.js');
    expect(inside('/srv/dist', '/../secret')).toBeNull();
    expect(inside('/srv/dist', '/a/../../dist-other/x')).toBeNull();
  });
});

describe('assets', () => {
  it('serves files, the page for any route (dots included), and 404 only for a missing asset', async () => {
    const dist = mkdtempSync(join(tmpdir(), 'dist-'));
    mkdirSync(join(dist, 'assets'));
    writeFileSync(join(dist, 'index.html'), 'page');
    writeFileSync(join(dist, 'assets', 'app.js'), 'js');
    const server = createServer(assets(dist));
    await new Promise<void>((r) => server.listen(0, '127.0.0.1', r));
    const base = `http://127.0.0.1:${(server.address() as AddressInfo).port}`;
    const get = async (path: string) => {
      const res = await fetch(base + path);
      return [res.status, await res.text()];
    };
    expect(await get('/assets/app.js')).toEqual([200, 'js']);
    expect(await get('/t/web-1/1797262784-0a1f')).toEqual([200, 'page']);
    expect(await get('/t/my.app/1797262784-0a1f')).toEqual([200, 'page']);
    expect(await get('/t/web-1.2')).toEqual([200, 'page']);
    expect(await get('/%E0%A4%A')).toEqual([200, 'page']);
    expect(await get('/assets/gone.js')).toEqual([404, 'not found']);
    server.close();
  });
});
