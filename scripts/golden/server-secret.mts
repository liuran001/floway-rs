// Generates crates/gateway/repo/tests/server-secret.generated.json from
// gateway/repo/src/server-secret.ts.
//
//   FLOWAY_TS_DIR=$PWD/.tools/floway node scripts/golden/server-secret.mts

import { execFileSync } from 'node:child_process';
import { writeFileSync } from 'node:fs';
import { dirname, join, resolve } from 'node:path';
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
const ss = await import(pathToFileURL(join(tsDir, 'gateway/repo/src/server-secret.ts')).href);

const secrets = ['0'.repeat(64), 'f'.repeat(64), '0123456789abcdef'.repeat(4), 'a1b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f60718293a4b5c6d7e8f90'];
const invalid = ['', 'F'.repeat(64), '0'.repeat(63), '0'.repeat(65), 'g'.repeat(64), ` ${'0'.repeat(63)}`];
const hex = (bytes: Uint8Array) => Buffer.from(bytes).toString('hex');

const vectors = {
  subkeys: secrets.map(secret => ({
    secret,
    affinity: hex(ss.deriveServerSecretSubkey(secret, 'affinity')),
    responsesContent: hex(ss.deriveServerSecretSubkey(secret, 'responses-content')),
    sidecar: hex(ss.deriveServerSecretSubkey(secret, 'sidecar')),
  })),
  invalid: invalid.map(secret => {
    try {
      ss.parseServerSecret(secret);
      return { secret, error: null };
    } catch (error) {
      return { secret, error: `${(error as Error).name}: ${(error as Error).message}` };
    }
  }),
};

const out = join(repoRoot, 'crates/gateway/repo/tests/server-secret.generated.json');
writeFileSync(out, `${JSON.stringify({ source: `Floway ${head(tsDir)} gateway/repo/src/server-secret.ts`, ...vectors }, null, 1)}\n`);
console.log(`wrote ${out}`);
