#!/usr/bin/env node
// Runs the claude-shield program that npm, pnpm or bun installed for this machine: the main
// package lists one package per platform in optionalDependencies, and each package manager keeps
// only the one whose os and cpu match.
'use strict';

const { spawnSync } = require('node:child_process');
const fs = require('node:fs');

const SCOPE = '@ndekocode';
const SUPPORTED = ['darwin-arm64', 'darwin-x64', 'linux-arm64', 'linux-x64'];
// The terminal sends these to the whole foreground group, the program included: node waits for
// the program to handle them instead of exiting first and handing the terminal back too early.
const TERMINAL_SIGNALS = ['SIGINT', 'SIGQUIT'];

function platformPackage(platform, arch) {
  const key = `${platform}-${arch}`;
  if (!SUPPORTED.includes(key)) {
    return null;
  }
  return `${SCOPE}/claude-shield-${key}`;
}

function fail(message) {
  process.stderr.write(`claude-shield: ${message}\n`);
  process.exit(1);
}

// Some package managers unpack files without their exec bit.
function makeExecutable(binary) {
  try {
    fs.accessSync(binary, fs.constants.X_OK);
  } catch {
    fs.chmodSync(binary, 0o755);
  }
}

function binaryPath() {
  const name = platformPackage(process.platform, process.arch);
  if (name === null) {
    const supported = SUPPORTED.join(', ');
    fail(`there is no build for ${process.platform}-${process.arch}. Builds exist for ${supported}.`);
  }
  try {
    return require.resolve(`${name}/bin/claude-shield`);
  } catch {
    fail(`the package ${name} is missing. It is an optional dependency: install again without --omit=optional (npm) or --no-optional (pnpm, yarn).`);
  }
}

function main() {
  const binary = binaryPath();
  makeExecutable(binary);
  for (const signal of TERMINAL_SIGNALS) {
    process.on(signal, () => {});
  }
  const args = process.argv.slice(2);
  const result = spawnSync(binary, args, { stdio: 'inherit' });
  if (result.error) {
    fail(`could not start ${binary}: ${result.error.message}`);
  }
  if (result.signal) {
    // End the same way, so the shell sees the program's signal.
    process.removeAllListeners(result.signal);
    process.kill(process.pid, result.signal);
  }
  const status = result.status ?? 1;
  process.exit(status);
}

module.exports = { platformPackage };

if (require.main === module) {
  main();
}
