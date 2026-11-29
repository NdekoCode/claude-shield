// Tests for the npm shim: run with `node --test packaging/npm/cli.test.js`.
const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { spawnSync } = require('node:child_process');

const SHIM = path.join(__dirname, 'claude-shield', 'bin', 'cli.js');
const SCOPE = '@ndekocode';
const HERE = `${process.platform}-${process.arch}`;

// A node_modules folder as npm leaves it: the main package with the shim, and the platform
// package for this machine holding `binary` (a shell script) at `mode`, unless binary is null.
function installed(binary, mode) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'shield-shim-'));
  const modules = path.join(root, 'node_modules', SCOPE);
  const mainBin = path.join(modules, 'claude-shield', 'bin');
  fs.mkdirSync(mainBin, { recursive: true });
  fs.copyFileSync(SHIM, path.join(mainBin, 'cli.js'));
  if (binary !== null) {
    const platform = path.join(modules, `claude-shield-${HERE}`);
    fs.mkdirSync(path.join(platform, 'bin'), { recursive: true });
    const manifest = { name: `${SCOPE}/claude-shield-${HERE}`, version: '0.0.0' };
    fs.writeFileSync(path.join(platform, 'package.json'), JSON.stringify(manifest));
    const program = path.join(platform, 'bin', 'claude-shield');
    fs.writeFileSync(program, `#!/bin/sh\n${binary}\n`);
    fs.chmodSync(program, mode);
  }
  return path.join(mainBin, 'cli.js');
}

function run(shim, args) {
  return spawnSync(process.execPath, [shim, ...args], { encoding: 'utf8' });
}

test('each supported platform maps to its package, others to none', () => {
  const { platformPackage } = require(SHIM);
  assert.equal(platformPackage('darwin', 'arm64'), '@ndekocode/claude-shield-darwin-arm64');
  assert.equal(platformPackage('darwin', 'x64'), '@ndekocode/claude-shield-darwin-x64');
  assert.equal(platformPackage('linux', 'arm64'), '@ndekocode/claude-shield-linux-arm64');
  assert.equal(platformPackage('linux', 'x64'), '@ndekocode/claude-shield-linux-x64');
  assert.equal(platformPackage('win32', 'x64'), null);
  assert.equal(platformPackage('linux', 'ia32'), null);
});

test('the arguments reach the binary and its exit code comes back', () => {
  const shim = installed('echo "$@"; exit 7', 0o755);
  const result = run(shim, ['install', '--no-tools']);
  assert.equal(result.stdout, 'install --no-tools\n');
  assert.equal(result.status, 7);
});

test('a binary that lost its exec bit still runs', () => {
  const shim = installed('exit 3', 0o644);
  const result = run(shim, []);
  assert.equal(result.status, 3, result.stderr);
});

test('a signal that ends the binary ends the shim the same way', () => {
  const shim = installed('kill -TERM $$', 0o755);
  const result = run(shim, []);
  assert.equal(result.signal, 'SIGTERM');
});

test('an interrupt that ends the binary ends the shim the same way', () => {
  const shim = installed('kill -INT $$', 0o755);
  const result = run(shim, []);
  assert.equal(result.signal, 'SIGINT');
});

test('a missing platform package names it and the fix', () => {
  const shim = installed(null, 0o755);
  const result = run(shim, ['install']);
  assert.equal(result.status, 1);
  assert.match(result.stderr, new RegExp(`${SCOPE}/claude-shield-${HERE}`));
  assert.match(result.stderr, /--omit=optional/);
});
