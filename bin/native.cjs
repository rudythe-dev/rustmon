'use strict';

const { execFileSync } = require('node:child_process');
const { accessSync, constants, realpathSync } = require('node:fs');
const path = require('node:path');

const root = path.join(__dirname, '..');
const name = process.platform === 'win32' ? 'rustmon.exe' : 'rustmon';
const bin = path.join(root, 'target', 'release', name);
const debug = path.join(root, 'target', 'debug', name);
const shim = path.join(__dirname, 'rustmon.cjs');

function executable(file) {
  try {
    accessSync(file, constants.X_OK);
    const resolved = realpathSync(file);
    if (resolved !== shim) return resolved;
  } catch {
    // Try the next installation location.
  }
  return undefined;
}

function configuredBinary() {
  return process.env.RUSTMON_BIN;
}

function findBinary() {
  const configured = configuredBinary();
  if (configured) {
    const selected = executable(path.resolve(configured));
    if (!selected) throw new Error('RUSTMON_BIN does not name an executable Rustmon binary');
    return selected;
  }
  for (const candidate of [bin, debug]) {
    const selected = executable(candidate);
    if (selected) return selected;
  }
  for (const dir of (process.env.PATH || '').split(path.delimiter).filter(Boolean)) {
    const selected = executable(path.join(dir, name));
    if (selected) return selected;
  }
  throw new Error('Rustmon binary missing. Build it with cargo build --release --locked or set RUSTMON_BIN.');
}

function build() {
  if (configuredBinary()) {
    findBinary();
  } else if (!executable(bin)) {
    execFileSync('cargo', ['build', '--release', '--locked', '--target-dir', path.join(root, 'target')], {
      cwd: root,
      stdio: 'inherit',
    });
  }
}

module.exports = { findBinary, build };
