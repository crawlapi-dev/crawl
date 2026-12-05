#!/usr/bin/env node
// node cli/npm/stage.mjs <binaries> <out> [notices]
// <binaries>/<rust-target>/crawl[.exe] → <out>/<package>/: the six platform packages and the
// launcher, each with both licenses (and THIRD-PARTY-NOTICES.txt on binary packages when given),
// checked to run no install script and to carry the version of Cargo.toml; the launcher also
// carries the README npm shows on its page.
import {
  chmodSync,
  copyFileSync,
  existsSync,
  mkdirSync,
  readFileSync,
  writeFileSync,
} from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

const HERE = dirname(fileURLToPath(import.meta.url));
const ROOT = join(HERE, '..');
const LAUNCHER = join(HERE, 'crawlapi');
const LICENSES = ['LICENSE-MIT', 'LICENSE-APACHE'];
// The Linux builds are static musl binaries, so they run on glibc and musl systems alike.
const TARGETS = [
  { target: 'aarch64-apple-darwin', name: 'darwin-arm64', os: 'darwin', cpu: 'arm64' },
  { target: 'x86_64-apple-darwin', name: 'darwin-x64', os: 'darwin', cpu: 'x64' },
  {
    target: 'x86_64-unknown-linux-musl',
    name: 'linux-x64-musl',
    os: 'linux',
    cpu: 'x64',
    libc: ['glibc', 'musl'],
  },
  {
    target: 'aarch64-unknown-linux-musl',
    name: 'linux-arm64-musl',
    os: 'linux',
    cpu: 'arm64',
    libc: ['glibc', 'musl'],
  },
  { target: 'x86_64-pc-windows-msvc', name: 'win32-x64', os: 'win32', cpu: 'x64' },
  { target: 'aarch64-pc-windows-msvc', name: 'win32-arm64', os: 'win32', cpu: 'arm64' },
];
const INSTALL_SCRIPTS = ['preinstall', 'install', 'postinstall', 'prepare'];

const [binaries, out, notices] = process.argv.slice(2);
if (!binaries || !out) {
  console.error('usage: node cli/npm/stage.mjs <binaries> <out> [notices]');
  process.exit(2);
}
if (notices && !existsSync(notices)) {
  throw new Error(`missing notices file ${notices}`);
}

const launcher = JSON.parse(readFileSync(join(LAUNCHER, 'package.json'), 'utf8'));
const cargo = readFileSync(join(ROOT, 'Cargo.toml'), 'utf8');
const version = /^version = "([^"]+)"$/m.exec(cargo)?.[1];
if (launcher.version !== version) {
  throw new Error(`crawlapi/package.json is ${launcher.version}, Cargo.toml is ${version}`);
}

const staged = [];
for (const { target, name, os, cpu, libc } of TARGETS) {
  const file = os === 'win32' ? 'crawl.exe' : 'crawl';
  const built = join(binaries, target, file);
  if (!existsSync(built)) throw new Error(`missing ${built}`);
  const pkg = `@crawlapi/cli-${name}`;
  if (launcher.optionalDependencies[pkg] !== version) {
    throw new Error(`crawlapi/package.json does not depend on ${pkg}@${version}`);
  }
  const dir = join(out, `cli-${name}`);
  mkdirSync(join(dir, 'bin'), { recursive: true });
  copyFileSync(built, join(dir, 'bin', file));
  chmodSync(join(dir, 'bin', file), 0o755);
  const pkgFiles = ['bin/', ...LICENSES];
  if (notices) {
    copyFileSync(notices, join(dir, 'THIRD-PARTY-NOTICES.txt'));
    pkgFiles.push('THIRD-PARTY-NOTICES.txt');
  }
  const manifest = {
    name: pkg,
    version,
    description: `The crawl binary for ${os}-${cpu}`,
    license: launcher.license,
    homepage: launcher.homepage,
    repository: launcher.repository,
    os: [os],
    cpu: [cpu],
    ...(libc ? { libc } : {}),
    files: pkgFiles,
    preferUnplugged: true,
  };
  writeFileSync(join(dir, 'package.json'), `${JSON.stringify(manifest, null, 2)}\n`);
  staged.push(dir);
}

const main = join(out, 'crawlapi');
mkdirSync(join(main, 'bin'), { recursive: true });
copyFileSync(join(LAUNCHER, 'package.json'), join(main, 'package.json'));
copyFileSync(join(LAUNCHER, 'bin', 'crawl.js'), join(main, 'bin', 'crawl.js'));
chmodSync(join(main, 'bin', 'crawl.js'), 0o755);
copyFileSync(join(ROOT, 'README.md'), join(main, 'README.md'));
staged.push(main);

for (const dir of staged) {
  for (const license of LICENSES) copyFileSync(join(ROOT, license), join(dir, license));
}

for (const dir of staged) {
  const scripts = JSON.parse(readFileSync(join(dir, 'package.json'), 'utf8')).scripts ?? {};
  const found = INSTALL_SCRIPTS.filter((script) => script in scripts);
  if (found.length > 0) throw new Error(`${dir} runs ${found.join(', ')} on install`);
}
console.log(staged.join('\n'));
