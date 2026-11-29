// Usage: node packaging/npm/build.mjs <dist-dir> [out-dir]
// Makes the five npm packages from the four release archives in <dist-dir> and packs each one
// into <out-dir> (default: <dist-dir>/npm). The version comes from Cargo.toml.
import { spawnSync } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const HERE = path.dirname(fileURLToPath(import.meta.url));
const ROOT = path.resolve(HERE, '..', '..');
const SCOPE = '@ndekocode';
// Rust target, then the npm os and cpu values for it.
const PLATFORMS = [
  ['aarch64-apple-darwin', 'darwin', 'arm64'],
  ['x86_64-apple-darwin', 'darwin', 'x64'],
  ['aarch64-unknown-linux-musl', 'linux', 'arm64'],
  ['x86_64-unknown-linux-musl', 'linux', 'x64'],
];

function fail(message) {
  process.stderr.write(`build.mjs: ${message}\n`);
  process.exit(1);
}

function run(program, args, cwd) {
  const result = spawnSync(program, args, { cwd, encoding: 'utf8' });
  if (result.status !== 0) {
    fail(`${program} ${args.join(' ')} failed: ${result.stderr}`);
  }
  return result.stdout;
}

function cargoVersion() {
  const manifest = fs.readFileSync(path.join(ROOT, 'Cargo.toml'), 'utf8');
  const found = manifest.match(/^version = "([^"]+)"$/m);
  if (found === null) {
    fail('no version line in Cargo.toml');
  }
  return found[1];
}

function readJson(file) {
  const text = fs.readFileSync(file, 'utf8');
  return JSON.parse(text);
}

function writeJson(file, value) {
  fs.writeFileSync(file, `${JSON.stringify(value, null, 2)}\n`);
}

function platformPackage(dist, out, version, [target, os, cpu]) {
  const name = `${SCOPE}/claude-shield-${os}-${cpu}`;
  const archive = path.join(dist, `claude-shield-${target}.tar.gz`);
  if (!fs.existsSync(archive)) {
    fail(`${archive} is missing: every platform package must exist before the main package lists it`);
  }
  const folder = path.join(out, `claude-shield-${os}-${cpu}`);
  fs.mkdirSync(path.join(folder, 'bin'), { recursive: true });
  const member = `claude-shield-${target}/claude-shield`;
  run('tar', ['-xzf', archive, '-C', folder, '--strip-components=1', member], ROOT);
  const unpacked = path.join(folder, 'claude-shield');
  const binary = path.join(folder, 'bin', 'claude-shield');
  fs.renameSync(unpacked, binary);
  fs.chmodSync(binary, 0o755);
  fs.copyFileSync(path.join(ROOT, 'LICENSE'), path.join(folder, 'LICENSE'));
  const readme = `# ${name}\n\nThe claude-shield program for ${os} ${cpu}. Install \`${SCOPE}/claude-shield\` instead: it picks this package for you.\n`;
  fs.writeFileSync(path.join(folder, 'README.md'), readme);
  const main = readJson(path.join(HERE, 'claude-shield', 'package.json'));
  writeJson(path.join(folder, 'package.json'), {
    name,
    version,
    description: `The claude-shield program for ${os} ${cpu}`,
    license: main.license,
    homepage: main.homepage,
    repository: main.repository,
    os: [os],
    cpu: [cpu],
    files: ['bin/claude-shield'],
    preferUnplugged: true,
  });
  return { name, folder };
}

function mainPackage(out, version, platformNames) {
  const folder = path.join(out, 'claude-shield');
  fs.mkdirSync(path.join(folder, 'bin'), { recursive: true });
  const template = path.join(HERE, 'claude-shield');
  fs.copyFileSync(path.join(template, 'bin', 'cli.js'), path.join(folder, 'bin', 'cli.js'));
  fs.chmodSync(path.join(folder, 'bin', 'cli.js'), 0o755);
  fs.copyFileSync(path.join(template, 'README.md'), path.join(folder, 'README.md'));
  fs.copyFileSync(path.join(ROOT, 'LICENSE'), path.join(folder, 'LICENSE'));
  const manifest = readJson(path.join(template, 'package.json'));
  manifest.version = version;
  const optional = {};
  for (const name of platformNames) {
    optional[name] = version;
  }
  manifest.optionalDependencies = optional;
  writeJson(path.join(folder, 'package.json'), manifest);
  return folder;
}

const [distArg, outArg] = process.argv.slice(2);
if (distArg === undefined) {
  fail('usage: node packaging/npm/build.mjs <dist-dir> [out-dir]');
}
const dist = path.resolve(distArg);
const defaultOut = path.join(dist, 'npm');
const out = path.resolve(outArg ?? defaultOut);
fs.rmSync(out, { recursive: true, force: true });
fs.mkdirSync(out, { recursive: true });
const version = cargoVersion();
const folders = [];
const names = [];
for (const platform of PLATFORMS) {
  const made = platformPackage(dist, out, version, platform);
  folders.push(made.folder);
  names.push(made.name);
}
folders.push(mainPackage(out, version, names));
for (const folder of folders) {
  const printed = run('npm', ['pack', '--silent', '--pack-destination', out], folder);
  const packed = path.join(out, printed.trim());
  process.stdout.write(`${packed}\n`);
}
