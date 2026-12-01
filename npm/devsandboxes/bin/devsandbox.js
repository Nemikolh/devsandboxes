#!/usr/bin/env node
// Runs the native binary with our argv and stdio, and ends as it did: its exit
// code, or its signal re-raised so our parent sees the same cause. It shares our
// terminal, so it gets Ctrl-C itself; we stay alive until it exits and relay the
// signals sent only to us.
'use strict';

const { spawn } = require('node:child_process');
const { binaryPath } = require('..');

let bin;
try {
  bin = binaryPath();
} catch (e) {
  console.error(e.message);
  process.exit(1);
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
