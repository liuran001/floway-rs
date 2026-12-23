// The TypeScript Floway this server is ported from. `FLOWAY_COMMIT` names the
// commit; its source is not part of this repository. What the binary embeds of
// it is copied into the crates, the rest is only needed to build the dashboard
// and to compare the two servers, and is checked out into `.tools/floway`.
//
// Usage: node scripts/floway.mjs                 check the commit out
//        node scripts/floway.mjs sync [commit]   move to a commit and copy its files
//        node scripts/floway.mjs check           whether the copies are of the commit
//   FLOWAY_TS_DIR  another checkout to use instead of .tools/floway

import { execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { existsSync, mkdirSync, readFileSync, readdirSync, realpathSync, rmSync, writeFileSync } from 'node:fs';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const REPOSITORY = 'https://github.com/liuran001/Floway.git';

const root = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const pin = join(root, 'FLOWAY_COMMIT');
export const flowayCommit = readFileSync(pin, 'utf8').trim();
export const flowayDir = resolve(process.env.FLOWAY_TS_DIR ?? join(root, '.tools/floway'));
export const migrationsDir = join(root, 'crates/gateway/repo/migrations');

/** What is copied: a file, or the files of a directory that `takes` accepts. */
const COPIES = [
  { from: 'LICENSE', to: 'LICENSE' },
  { from: 'gateway/data-plane/src/codex/catalog/bundled.json', to: 'crates/gateway/data-plane/assets/codex-catalog.json' },
  { from: 'gateway/repo/migrations/', to: 'crates/gateway/repo/migrations/', takes: name => name.endsWith('.sql') },
  { from: 'gateway/agent-setup/runtime/installers/', to: 'crates/gateway/agent-setup/installers/', takes: name => !name.endsWith('.d.mts') },
];

const git = (args, options = {}) => execFileSync('git', ['-C', flowayDir, ...args], { maxBuffer: 2 ** 28, ...options });

const has = commit => {
  try {
    git(['cat-file', '-e', `${commit}^{commit}`], { stdio: 'ignore' });
    return true;
  } catch {
    return false;
  }
};

/** Checks `commit` out, after fetching it if it is not there. */
export const checkOut = (commit = flowayCommit) => {
  if (!existsSync(join(flowayDir, '.git'))) {
    mkdirSync(dirname(flowayDir), { recursive: true });
    execFileSync('git', ['clone', '--quiet', '--filter=blob:none', '--no-checkout', '-c', 'core.autocrlf=false', REPOSITORY, flowayDir], { stdio: 'inherit' });
  }
  if (!has(commit)) git(['fetch', '--quiet', 'origin'], { stdio: 'inherit' });
  const at = git(['rev-parse', `${commit}^{commit}`], { encoding: 'utf8' }).trim();
  const isEmpty = !existsSync(join(flowayDir, 'package.json'));
  if (isEmpty || git(['rev-parse', 'HEAD'], { encoding: 'utf8' }).trim() !== at) git(['checkout', '--quiet', '--detach', at], { stdio: 'inherit' });
  return at;
};

/** `[path here, git blob id, path there]` of all copies at `commit`. */
const copiesAt = commit => COPIES.flatMap(({ from, to, takes }) => {
  const listed = git(['ls-tree', '-r', '-z', commit, '--', from], { encoding: 'utf8' }).split('\0').filter(Boolean);
  if (listed.length === 0) throw new Error(`Floway ${commit} has no ${from}`);
  return listed
    .map(line => /^\d+ blob ([0-9a-f]+)\t(.*)$/s.exec(line))
    .filter(([, , path]) => takes?.(path) ?? true)
    .map(([, blob, path]) => [to + path.slice(from.length), blob, path]);
});

const filesHere = () => COPIES.flatMap(({ to, takes }) => takes
  ? (existsSync(join(root, to)) ? readdirSync(join(root, to), { recursive: true, withFileTypes: true }) : [])
    .filter(entry => entry.isFile())
    .map(entry => to + join(entry.parentPath, entry.name).slice(join(root, to).length).replaceAll('\\', '/'))
  : existsSync(join(root, to)) ? [to] : []);

const blobId = bytes => createHash('sha1').update(`blob ${bytes.length}\0`).update(bytes).digest('hex');

const sync = commit => {
  const at = checkOut(commit);
  for (const path of filesHere()) rmSync(join(root, path));
  for (const [here, , there] of copiesAt(at)) {
    mkdirSync(dirname(join(root, here)), { recursive: true });
    writeFileSync(join(root, here), git(['show', `${at}:${there}`]));
  }
  writeFileSync(pin, `${at}\n`);
  console.log(`at Floway ${at}`);
};

const check = () => {
  const expected = new Map(copiesAt(checkOut()));
  const wrong = [
    ...[...expected].filter(([path, blob]) => !existsSync(join(root, path)) || blobId(readFileSync(join(root, path))) !== blob).map(([path]) => path),
    ...filesHere().filter(path => !expected.has(path)),
  ];
  for (const path of wrong) console.error(`not as in Floway ${flowayCommit}: ${path}`);
  if (wrong.length > 0) process.exit(1);
  console.log(`${expected.size} files are as in Floway ${flowayCommit}`);
};

const isRun = process.argv[1] !== undefined && realpathSync.native(process.argv[1]) === realpathSync.native(fileURLToPath(import.meta.url));
if (isRun) {
  const [command, commit = flowayCommit] = process.argv.slice(2);
  if (command === 'sync') sync(commit);
  else if (command === 'check') check();
  else if (command === undefined) console.log(`Floway ${checkOut()} is in ${flowayDir}`);
  else throw new Error(`unknown command ${command}`);
}
