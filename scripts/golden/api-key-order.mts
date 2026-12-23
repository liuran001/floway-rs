// Generates crates/gateway/contracts/tests/api-key-order.generated.json: names
// sorted by gateway/contracts/src/api-key.ts `compareApiKeyNames`
// (Intl.Collator('en', { numeric: true }) with a code-unit tie-break).
//
//   FLOWAY_TS_DIR=$PWD/.tools/floway node --import ./scripts/golden/ts-loader.mjs scripts/golden/api-key-order.mts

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

const { compareApiKeyNames } = await import(pathToFileURL(join(tsDir, 'gateway/contracts/src/api-key.ts')).href);

const names = [
  'alpha', 'Alpha', 'ALPHA', 'beta', 'Beta', 'b', 'B', 'a', 'A', '', ' ', '  a', 'a ', 'a-b', 'a_b', 'a.b', 'a b', 'ab',
  'key 2', 'key 10', 'key 1', 'key 01', 'key 001', 'key 1.5', 'key 1,5', 'key-2', 'key-10', 'key2', 'key10', 'Key 2',
  'v1.10', 'v1.9', 'v1.09', 'v10', 'v9', '0', '00', '007', '7', '1e3', '1000', '١٢', '12', '²', '½', 'Ⅻ',
  'café', 'cafe', 'Café', 'CAFE', 'cafë', 'caff', 'résumé', 'resume', 'Ärger', 'arger', 'Zebra', 'zebra', 'Øre', 'ore',
  'ß', 'ss', 'SS', 'æ', 'ae', 'Æ', 'ﬁ', 'fi', 'ı', 'i', 'İ', 'I', 'ŉ', 'ǆ', 'dž',
  '生产', '测试', '开发', '测试2', '测试10', 'テスト', 'てすと', '한국', 'Ελληνικά', 'Русский', 'русский', 'עברית', 'العربية',
  '😀', '😀2', '😀10', '🔑 prod', '🔑 dev', '\u{1F600}a', '\u{FFFF}', '\u{E000}', 'a\u0301', 'á', 'a\u0000b', 'a\tb', 'a\nb',
  '#1', '#10', '#2', '$', '%', '&', '(', ')', '*', '+', ',', '-', '.', '/', ':', ';', '<', '=', '>', '?', '@', '[', '\\', ']', '^', '_', '`', '{', '|', '}', '~',
  'prod', 'prod-1', 'prod-2', 'prod-10', 'Prod 2', 'prod_2', 'prod.2', 'staging', 'Staging', 'test', 'TEST', 'Test',
  'openai-key', 'OpenAI key', 'claude', 'Claude 3.5', 'claude 3.7', 'claude 4', 'gemini-2.5-pro', 'gemini-2.5-flash', 'gpt-4o', 'gpt-4.1', 'gpt-5',
];
const sorted = names.toSorted(compareApiKeyNames);
const pairs: [string, string, number][] = [];
for (let i = 0; i < names.length; i += 3) {
  for (let j = 0; j < names.length; j += 5) pairs.push([names[i]!, names[j]!, Math.sign(compareApiKeyNames(names[i], names[j]))]);
}

const outFile = join(repoRoot, 'crates/gateway/contracts/tests/api-key-order.generated.json');
writeFileSync(outFile, `${JSON.stringify({ icu: process.versions.icu, unicode: process.versions.unicode, sorted, pairs })}\n`);
console.log(`wrote ${sorted.length} names and ${pairs.length} pairs to ${outFile}`);
