// Builds the dashboard of the pinned `floway` submodule into `web/dist`, where
// `crates/floway/build.rs` picks it up. `web/dashboard.patch` takes out what
// this server does not have.
//
// Usage: node scripts/build-web.mjs
//   PNPM  the package manager to run (default: pnpm)
//   KEEP  set to leave the patched tree in place without building it

import { execFileSync, execSync } from 'node:child_process';
import { cpSync, existsSync, mkdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { dirname, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const root = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const source = resolve(root, 'floway');
const tree = resolve(root, 'target/web');
const dist = resolve(root, 'web/dist');
const patch = resolve(root, 'web/dashboard.patch');

// What the web stage of the submodule's docker/Dockerfile copies.
const inputs = [
  'package.json', 'pnpm-lock.yaml', 'pnpm-workspace.yaml', 'tsconfig.base.json',
  'patches', 'libs', 'upstreams', 'gateway', 'web',
];

const commit = execFileSync('git', ['-C', source, 'rev-parse', 'HEAD'], { encoding: 'utf8' }).trim();

// Installed packages stay between builds; everything else is made anew.
mkdirSync(tree, { recursive: true });
execFileSync('git', ['init', '--quiet', tree]);
execFileSync('git', ['-C', tree, 'clean', '-fdxq', '-e', 'node_modules']);
const archive = resolve(root, 'target/web.tar');
execFileSync('git', [
  '-C', source, '-c', 'core.autocrlf=false', 'archive', '--format=tar', '-o', archive, 'HEAD', '--',
  ...inputs, ':(exclude,glob)**/CLAUDE.md',
]);
// Relative names, since GNU tar takes `E:` for a host.
execFileSync('tar', ['-xf', '../web.tar'], { cwd: tree });
rmSync(archive);
if (existsSync(patch)) {
  execFileSync('git', ['-C', tree, 'apply', '--whitespace=nowarn', patch], { stdio: 'inherit' });
}

if (!process.env.KEEP) {
  const pnpm = process.env.PNPM ?? 'pnpm';
  const run = args => execSync(`${pnpm} ${args}`, {
    cwd: tree,
    stdio: 'inherit',
    env: { ...process.env, CI: 'true' },
  });
  run('install --frozen-lockfile --ignore-scripts --filter @floway-dev/web...');
  run('run build:web');

  rmSync(dist, { recursive: true, force: true });
  cpSync(resolve(tree, 'web/app/dist/client'), resolve(dist, 'client'), { recursive: true });
  // `build.rs` refuses a bundle of another commit or patch.
  writeFileSync(resolve(dist, 'floway-commit'), commit);
  writeFileSync(resolve(dist, 'dashboard.patch'), readFileSync(patch));
}
