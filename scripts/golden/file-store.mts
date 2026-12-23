// Generates crates/libs/platform/tests/file-store-keys.generated.json: where the
// Node target's FsFileStore puts each key, relative to its root.
//
//   FLOWAY_TS_DIR=$PWD/.tools/floway node scripts/golden/file-store.mts
//
// Run it on Linux (POSIX `path`) for the deployment's semantics.

import { execFileSync } from 'node:child_process';
import { mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join, relative, resolve, sep } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { flowayCommit } from '../floway.mjs';

const here = dirname(fileURLToPath(import.meta.url));
const repoRoot = resolve(here, '../..');
const tsDir = process.env.FLOWAY_TS_DIR;
if (!tsDir) throw new Error('set FLOWAY_TS_DIR to a Floway checkout with installed dependencies');
const head = (dir: string) => execFileSync('git', ['-C', dir, 'rev-parse', 'HEAD'], { encoding: 'utf8' }).trim();
if (head(tsDir) !== flowayCommit) {
  throw new Error(`FLOWAY_TS_DIR is at ${head(tsDir)}, FLOWAY_COMMIT is ${flowayCommit}`);
}
const { FsFileStore } = await import(pathToFileURL(join(tsDir, 'platforms/node/src/fs-file-store.ts')).href);

const keys = [
  'a', 'a/b/c.json', 'a//b', './a/./b', 'a/../b', 'a/b/..', '', '.', '..', '../x', 'a/../../x', '/etc/passwd',
  'dumps/2026-12-21/abc.json.gz', 'responses/k1/s1/0123abcd-text.txt', 'imgwebp:abc:10x10:webp:q80', 'a b/c d', 'ünï/çødé',
];
const root = mkdtempSync(join(tmpdir(), 'floway-store-'));
try {
  const store = new FsFileStore(root);
  const vectors = keys.map(key => {
    try {
      const path: string = (store as unknown as { pathFor(k: string): string }).pathFor(key);
      return { key, segments: relative(resolve(root), path).split(sep).filter(Boolean) };
    } catch (error) {
      return { key, error: (error as Error).message };
    }
  });
  const out = join(repoRoot, 'crates/libs/platform/tests/file-store-keys.generated.json');
  writeFileSync(out, `${JSON.stringify({ source: `Floway ${head(tsDir)} platforms/node/src/fs-file-store.ts on ${process.platform}`, vectors }, null, 1)}\n`);
  console.log(`wrote ${out}`);
} finally {
  rmSync(root, { recursive: true, force: true });
}
