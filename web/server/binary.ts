// The `devsandbox` binary the npm client spawns: `DEVSANDBOX_BINARY`, else the one on `PATH`
// (the client's own fallback, the platform packages, isn't installed in a linked checkout).
// The npm package's wrapper (`bin/devsandbox.js`, what `npm i -g` and `node_modules/.bin` hold)
// is resolved to its platform package's native binary: the wrapper reads `DEVSANDBOX_BINARY`
// itself, so set to a wrapper it would launch wrappers.

import { accessSync, constants, realpathSync } from 'node:fs';
import { createRequire } from 'node:module';
import { basename, delimiter, dirname, join } from 'node:path';

export function findBinary(env: NodeJS.ProcessEnv, platform = `${process.platform}-${process.arch}`): string {
  const found = env.DEVSANDBOX_BINARY || onPath(env.PATH ?? '');
  if (!found) throw new Error('no `devsandbox` on PATH; set DEVSANDBOX_BINARY to its path');
  const real = realpath(found);
  if (basename(real) !== 'devsandbox.js') return found;
  const pkg = `@devsandboxes/${platform}`;
  try {
    const manifest = createRequire(join(dirname(dirname(real)), 'package.json')).resolve(`${pkg}/package.json`);
    return join(dirname(manifest), 'bin', 'devsandbox');
  } catch {
    throw new Error(`${found} is the npm package's wrapper, and its native binary (${pkg}) isn't installed beside it`);
  }
}

function onPath(path: string): string | null {
  for (const dir of path.split(delimiter)) {
    if (!dir) continue;
    const file = join(dir, 'devsandbox');
    try {
      accessSync(file, constants.X_OK);
      return file;
    } catch {}
  }
  return null;
}

function realpath(file: string): string {
  try {
    return realpathSync(file);
  } catch {
    return file;
  }
}
