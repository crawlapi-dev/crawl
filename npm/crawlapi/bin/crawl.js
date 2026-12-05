#!/usr/bin/env node

const { spawnSync } = require('node:child_process');

const PACKAGES = {
  'darwin arm64': '@crawlapi/cli-darwin-arm64',
  'darwin x64': '@crawlapi/cli-darwin-x64',
  'linux x64': '@crawlapi/cli-linux-x64-musl',
  'linux arm64': '@crawlapi/cli-linux-arm64-musl',
  'win32 x64': '@crawlapi/cli-win32-x64',
  'win32 arm64': '@crawlapi/cli-win32-arm64',
};

function binary() {
  const name = PACKAGES[`${process.platform} ${process.arch}`];
  const file = process.platform === 'win32' ? 'crawl.exe' : 'crawl';
  try {
    return name && require.resolve(`${name}/bin/${file}`);
  } catch {
    return null;
  }
}

const path = binary();
if (!path) {
  process.stderr.write(
    `crawl: no binary for ${process.platform}-${process.arch} came with this install ` +
      '(were optional dependencies left out?). Install it directly:\n' +
      (process.platform === 'win32'
        ? '  irm https://crawlapi.dev/install.ps1 | iex\n'
        : '  curl -fsSL https://crawlapi.dev/install.sh | sh\n'),
  );
  process.exit(1);
}

// Ctrl-C reaches crawl through the terminal; this process waits for its exit code instead of dying first.
process.on('SIGINT', () => {});
const result = spawnSync(path, process.argv.slice(2), { stdio: 'inherit' });
if (result.error) {
  process.stderr.write(`crawl: ${result.error.message}\n`);
  process.exit(1);
}
if (result.signal) {
  process.removeAllListeners('SIGINT');
  process.kill(process.pid, result.signal);
}
process.exit(result.status ?? 1);
