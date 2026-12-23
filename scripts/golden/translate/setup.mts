// What all generators of translation vectors run the TypeScript implementation in.

import { execFileSync } from 'node:child_process';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { flowayCommit } from '../../floway.mjs';

export const repoRoot = resolve(dirname(fileURLToPath(import.meta.url)), '../../..');
const tsDir = process.env.FLOWAY_TS_DIR;
if (!tsDir) throw new Error('set FLOWAY_TS_DIR to a Floway checkout with installed dependencies');
const head = (dir: string) => execFileSync('git', ['-C', dir, 'rev-parse', 'HEAD'], { encoding: 'utf8' }).trim();
if (head(tsDir) !== flowayCommit) throw new Error('FLOWAY_TS_DIR is not at FLOWAY_COMMIT');

// Ids and times are the same on every run, and in the Rust test.
const fill = (bytes: Uint8Array) => bytes.map((_, index) => (index * 17 + 1) & 255);
Object.defineProperty(globalThis.crypto, 'getRandomValues', { value: (bytes: Uint8Array) => { bytes.set(fill(bytes)); return bytes; } });
Object.defineProperty(globalThis.crypto, 'randomUUID', {
  value: () => {
    const bytes = fill(new Uint8Array(16));
    bytes[6] = (bytes[6]! & 0x0f) | 0x40;
    bytes[8] = (bytes[8]! & 0x3f) | 0x80;
    const hex = Buffer.from(bytes).toString('hex');
    return [hex.slice(0, 8), hex.slice(8, 12), hex.slice(12, 16), hex.slice(16, 20), hex.slice(20)].join('-');
  },
});
Date.now = () => 1_700_000_000_123;
console.warn = () => {};

export const ts = (path: string) => import(pathToFileURL(join(tsDir, 'libs', path)).href);
export const { parseJSONWithRawNumbers } = await ts('json/shared/src/json.ts');
const { TranslateInputException } = await ts('translate/src/shared/input-error.ts');

// The engine's own words for malformed JSON are not part of the contract, and
// neither is how the output IR names the state a broken stream leads to, or that
// TypeScript runs into a member of nothing.
export const describe = (error: any) => error instanceof TranslateInputException ? { inputError: error.failure }
  : { error: error instanceof SyntaxError ? 'SyntaxError' : error.message.includes('output IR') ? 'output IR' : /^Cannot (read|destructure) propert/.test(error.message) ? 'crash' : error.message };
