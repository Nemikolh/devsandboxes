#!/usr/bin/env node
// Runs the native binary with our argv and stdio, and ends as it did: its exit
// code, or its signal re-raised so our parent sees the same cause. It shares our
// terminal, so it gets Ctrl-C itself; we stay alive until it exits and relay the
// signals sent only to us.
'use strict';

const { spawn } = require('node:child_process');
const { realpathSync } = require('node:fs');
const path = require('node:path');
const { binaryPath } = require('..');

let bin;
try {
  bin = binaryPath();
} catch (e) {
  console.error(e.message);
  process.exit(1);
}

if (isNpmWrapper(bin)) {
  console.error(
    `devsandbox: DEVSANDBOX_BINARY (${bin}) is an npm wrapper like this one, not the devsandbox binary; ` +
      "point it at the native binary, or unset it to use this package's own",
  );
  process.exit(1);
}

function isNpmWrapper(file) {
  try {
    return path.basename(realpathSync(file)) === path.basename(__filename);
  } catch {
    return false;
  }
}

const child = spawn(bin, process.argv.slice(2), { stdio: 'inherit' });

for (const sig of ['SIGINT', 'SIGTERM', 'SIGHUP']) {
  process.on(sig, () => child.kill(sig));
}

child.on('error', (e) => {
  console.error(`devsandbox: failed to start ${bin}: ${e.message}`);
  process.exit(1);
});

child.on('exit', (code, signal) => {
  if (signal) {
    process.removeAllListeners(signal);
    process.kill(process.pid, signal);
  } else {
    process.exit(code ?? 1);
  }
});
