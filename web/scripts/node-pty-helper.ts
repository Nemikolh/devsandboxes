// node-pty 1.1.0's prebuilt `spawn-helper` ships without its exec bit, so every spawn fails with
// `posix_spawnp failed`; restore it after each install.

import { chmodSync, existsSync, statSync } from 'node:fs';
import { createRequire } from 'node:module';
import { dirname, join } from 'node:path';

const root = dirname(createRequire(import.meta.url).resolve('node-pty/package.json'));
const helper = join(root, 'prebuilds', `${process.platform}-${process.arch}`, 'spawn-helper');
if (existsSync(helper) && (statSync(helper).mode & 0o111) === 0) chmodSync(helper, 0o755);
