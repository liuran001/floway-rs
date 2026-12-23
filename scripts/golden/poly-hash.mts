// Generates crates/libs/poly-hash/tests/vectors.generated.json from the
// TypeScript implementation (libs/poly-hash) at the pinned Floway commit.
//
//   FLOWAY_TS_DIR=$PWD/.tools/floway node scripts/golden/poly-hash.mts
//
// FLOWAY_TS_DIR must be a Floway checkout with installed dependencies whose
// HEAD equals FLOWAY_COMMIT.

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

const ph = await import(pathToFileURL(join(tsDir, 'libs/poly-hash/src/index.ts')).href);

// Deterministic bytes: an LCG, so the Rust test regenerates the same input.
const bytesOf = (length: number, seed: number): Uint8Array => {
  const out = new Uint8Array(length);
  let x = seed >>> 0;
  for (let i = 0; i < length; i++) {
    x = (Math.imul(x, 1103515245) + 12345) >>> 0;
    out[i] = x >>> 24;
  }
  return out;
};

const keys = [
  { secret: 'a', domain: '' },
  { secret: '0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef', domain: 'floway:responses-content:v3' },
  { secret: 'sécret 🔑', domain: 'dömain' },
];
const lengths = [1, 2, 15, 16, 17, 255, 256, 1023, 1024, 1025, 2047, 2048, 2049, 5000];
const texts = ['', 'a', 'hello world', 'héllo wörld', '中文内容', 'emoji 🎉👍🏽 mix', 'x'.repeat(255), 'é'.repeat(700), '🎉'.repeat(1300)];
const splits = [[0], [1], [7, 1000], [1023, 1], [1024], [3, 1500, 2]];

const vectors = keys.map(({ secret, domain }) => {
  const key = ph.derivePolyHashKey(secret, domain);
  const show = (digest: { hash: bigint; byteLength: number }) => ({
    hex: ph.formatPolyHashDigestHex(digest),
    byteLength: digest.byteLength,
    final: ph.finalizePolyHashHex(key, digest),
  });
  const bytes = lengths.map(length => ({ length, seed: length * 7 + 1, ...show(ph.hashBytes(key, bytesOf(length, length * 7 + 1))) }));
  const strings = texts.map(text => ({ text, ...show(ph.hashUtf8String(key, text)) }));
  // Streaming: the same 5000 bytes fed in the listed chunk sizes, remainder last.
  const whole = bytesOf(5000, 99);
  const streamed = splits.map(sizes => {
    const hasher = ph.createPolyHasher(key);
    let offset = 0;
    for (const size of sizes) {
      hasher.updateBytes(whole.subarray(offset, offset + size));
      offset += size;
    }
    hasher.updateBytes(whole.subarray(offset));
    return { sizes, ...show(hasher.digest()) };
  });
  // Combination: H(a) ⊕ H(b) for several split points, through combinePolyHash
  // and through updateDigest after buffered bytes.
  const combined = [0, 1, 1024, 1500, 4999, 5000].map(at => {
    const left = ph.hashBytes(key, whole.subarray(0, at));
    const right = ph.hashBytes(key, whole.subarray(at));
    const viaHasher = ph.createPolyHasher(key).updateBytes(whole.subarray(0, at)).updateDigest(right).digest();
    return { at, combine: show(ph.combinePolyHash(key, left, right)), viaHasher: show(viaHasher) };
  });
  // A digest longer than one block shifts through pow2Powers.
  const big = ph.hashBytes(key, bytesOf(70_000, 5));
  const prefixed = ph.createPolyHasher(key).updateUtf8String('prefix ').updateDigest(big).updateUtf8String(' suffix').digest();
  return { secret, domain, empty: show(ph.EMPTY_POLY_HASH_DIGEST), bytes, strings, streamed, combined, prefixedLarge: show(prefixed) };
});

const out = join(repoRoot, 'crates/libs/poly-hash/tests/vectors.generated.json');
writeFileSync(out, `${JSON.stringify({ source: `Floway ${head(tsDir)} libs/poly-hash`, vectors }, null, 1)}\n`);
console.log(`wrote ${out}`);
