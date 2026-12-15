import { spawnSync } from 'node:child_process';
import { chmodSync, mkdirSync, mkdtempSync, realpathSync, symlinkSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { describe, expect, it } from 'vitest';
import { findBinary } from './binary.ts';

function executable(file: string): string {
  mkdirSync(join(file, '..'), { recursive: true });
  writeFileSync(file, '#!/bin/sh\n');
  chmodSync(file, 0o755);
  return file;
}

function npmInstall(withPlatform = true): { wrapper: string; native: string } {
  const modules = join(mkdtempSync(join(tmpdir(), 'dsbx-bin-')), 'node_modules');
  const real = executable(join(modules, 'devsandboxes', 'bin', 'devsandbox.js'));
  writeFileSync(join(modules, 'devsandboxes', 'package.json'), '{"name":"devsandboxes"}');
  const native = join(modules, '@devsandboxes', 'test-arch', 'bin', 'devsandbox');
  if (withPlatform) {
    executable(native);
    writeFileSync(join(modules, '@devsandboxes', 'test-arch', 'package.json'), '{"name":"@devsandboxes/test-arch"}');
  }
  mkdirSync(join(modules, '.bin'));
  symlinkSync(real, join(modules, '.bin', 'devsandbox'));
  return { wrapper: join(modules, '.bin', 'devsandbox'), native };
}

describe('findBinary', () => {
  it('takes DEVSANDBOX_BINARY first, else the first devsandbox on PATH', () => {
    const a = executable(join(mkdtempSync(join(tmpdir(), 'dsbx-bin-')), 'a', 'devsandbox'));
    const b = executable(join(a, '..', '..', 'b', 'devsandbox'));
    expect(findBinary({ DEVSANDBOX_BINARY: a, PATH: join(b, '..') })).toBe(a);
    expect(findBinary({ PATH: ['/nowhere', join(b, '..'), join(a, '..')].join(':') })).toBe(b);
    expect(() => findBinary({ PATH: '/nowhere' })).toThrow('no `devsandbox` on PATH');
  });

  it('resolves the npm wrapper to its native binary, so the wrapper never launches itself', () => {
    const { wrapper, native } = npmInstall();
    expect(realpathSync(findBinary({ DEVSANDBOX_BINARY: wrapper }, 'test-arch'))).toBe(realpathSync(native));
    expect(realpathSync(findBinary({ PATH: join(wrapper, '..') }, 'test-arch'))).toBe(realpathSync(native));
  });

  it('refuses a wrapper whose native binary is missing', () => {
    const { wrapper } = npmInstall(false);
    expect(() => findBinary({ DEVSANDBOX_BINARY: wrapper }, 'test-arch')).toThrow(
      "is the npm package's wrapper, and its native binary (@devsandboxes/test-arch) isn't installed",
    );
  });
});

describe("the npm package's wrapper", () => {
  it('refuses a DEVSANDBOX_BINARY that is a wrapper instead of launching it', () => {
    const wrapper = resolve(import.meta.dirname, '../../npm/devsandboxes/bin/devsandbox.js');
    const run = spawnSync(process.execPath, [wrapper, '--version'], {
      env: { ...process.env, DEVSANDBOX_BINARY: npmInstall().wrapper },
      encoding: 'utf8',
      timeout: 10_000,
    });
    expect([run.status, run.stderr]).toEqual([1, expect.stringContaining('is an npm wrapper like this one')]);
  });
});
