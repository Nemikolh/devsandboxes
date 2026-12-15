// The built page from `dist/`; any other path without a file is the page itself, which routes it
// (an instance name may hold a dot, so a path with an extension can be a route too). Only a missing
// file under `/assets/` is a 404.

import { readFile } from 'node:fs/promises';
import { extname, join, normalize, sep } from 'node:path';
import type { Handler } from './http.ts';

const TYPES: Record<string, string> = {
  '.html': 'text/html; charset=utf-8',
  '.js': 'text/javascript; charset=utf-8',
  '.css': 'text/css; charset=utf-8',
  '.svg': 'image/svg+xml',
  '.png': 'image/png',
  '.ico': 'image/x-icon',
  '.json': 'application/json',
};

export function assets(dist: string): Handler {
  return (req, res) => {
    if (req.method !== 'GET' && req.method !== 'HEAD') {
      res.writeHead(405).end();
      return;
    }
    let path: string;
    try {
      path = decodeURIComponent(new URL(req.url ?? '/', 'http://localhost').pathname);
    } catch {
      path = '/';
    }
    const file = inside(dist, path);
    const page = join(dist, 'index.html');
    const fallback = () => (isAsset(path) ? Promise.reject(new Error('not found')) : send(page));
    void (file && extname(file) ? send(file).catch(fallback) : send(page)).then(
      ({ body, type }) => {
        res.writeHead(200, { 'content-type': type, 'cache-control': 'no-cache' });
        res.end(req.method === 'HEAD' ? undefined : body);
      },
      () => {
        res.writeHead(404, { 'content-type': 'text/plain; charset=utf-8' });
        res.end(isAsset(path) ? 'not found' : 'The page isn\'t built: run `pnpm build`, then `pnpm start` again.');
      },
    );
  };
}

export function isAsset(path: string): boolean {
  return path.startsWith('/assets/');
}

export function inside(root: string, path: string): string | null {
  const file = normalize(join(root, path));
  return file === root || file.startsWith(root + sep) ? file : null;
}

async function send(file: string): Promise<{ body: Buffer; type: string }> {
  return { body: await readFile(file), type: TYPES[extname(file)] ?? 'application/octet-stream' };
}
