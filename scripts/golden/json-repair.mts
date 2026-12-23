// Generates crates/libs/json-repair/tests/vectors.generated.json from the npm
// package that the TypeScript gateway repairs tool arguments with.
//
//   FLOWAY_TS_DIR=$PWD/.tools/floway node scripts/golden/json-repair.mts [count] [seed] [file]
//
// FLOWAY_TS_DIR must be a Floway checkout with installed dependencies.

import { writeFileSync } from 'node:fs';
import { createRequire } from 'node:module';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const here = dirname(fileURLToPath(import.meta.url));
const tsDir = process.env.FLOWAY_TS_DIR;
if (!tsDir) throw new Error('set FLOWAY_TS_DIR to a Floway checkout with installed dependencies');
const { jsonrepair } = createRequire(join(tsDir, 'gateway/data-plane/package.json'))('jsonrepair') as {
  jsonrepair: (text: string) => string;
};

const [count = '600', seed = '7', file] = process.argv.slice(2);
let state = Number(seed) >>> 0;
const below = (limit: number): number => {
  state = (Math.imul(state, 1103515245) + 12345) >>> 0;
  return Math.floor((state / 2 ** 32) * limit);
};
const oneOf = <T>(items: readonly T[]): T => items[below(items.length)]!;

const WRITTEN = [
  '{name: \'John\', age: 3, }', '```json\n{"a": 1}\n```', '[1,2,3,...]', '{"a":2,...}', '[...,7,8,9]',
  'callback({"a": NumberLong("2")});', '{"a":"b,c,"d":"e"}', '["hello, "world"]', '{"a": "The TV is 72""}',
  '"hello" + " world"', '["a" + "b" + \'c\', "x" + 3]', '{"a":1}\n{"b":2}\n', '1,2,3', '{"url": https://example.com/a?b=c, "c": 1}',
  '["https://example.com/a, "b"]', '{&quot;a&quot;: &quot;x &amp; y&quot;}', '{"a": &#34;b&#x22;}', '{\\"a\\": \\"b\\"}', '/* c */ {"a": /b\\/c/} // end',
  '{"a": 00123, "b": -.5, "c": 2., "d": 1e, "e": -, "f": 1a}', '[True, False, None, undefined]', '{"a": "b\\u26', '{"a": "\\u12xy"}',
  '{"a": "one\\\ntwo", "b": "\\q"}', '{“a”: ‘b’, `c`: ´d´}', '{"a" "b"}', '{"a" 1 "b" 2}', '{"a":}', '{"a"', '{', '[', '', ' ', '}', ']', ',',
  '{"a":[1,2', '{"a":[{"b":1}, {"c"', '{"q":["a [b"]}', '{"q":"use {"}', '{"a": "x\ty\nz"}', '{"a": "x\u0001"}', '[1 2 3]', '[\'it\'s\']', '{"q": "say "hi" now"}',
  '{"a":1}}', '[1]]]', '{,"a":1}', '[,1]', '[1,,2]', '{"a":1,,"b":2}', '\u00a0{\u2003"a"\ufeff:1}', '+', '"a" +', '"a" + 1', '{"a": "b" "c": "d"}', 'null null', '{"a": abc def, "b": x:y}',
] as const;
const VALUES = [
  { search_query: [{ q: 'rust (language) "async"', recency: 7, domains: ['example.com', 'docs.rs'] }], response_length: 'short' },
  { open: [{ ref_id: 'https://example.com/a?b=c&d=[e]' }, { ref_id: 'turn0search1', lineno: 12 }] },
  { find: [{ ref_id: 'https://example.com', pattern: "it's {here}" }], a: [true, false, null, -1.5e10, 0.25, ''] },
  ['a, b', 'c: d', { 'e f': 'g\nh\\i/j' }, [[], {}], '天气 😀 “quoted”'],
  { image_query: [{ q: 'cats' }], nested: { a: { b: { c: [1, [2, [3]]] } } } },
] as const;
const PIECES = [
  '"', "'", '\\', ',', ':', '{', '}', '[', ']', '(', ')', '\n', ' ', '/', '+', '-', '.', '0', '7', 'e', 'a', 'null', 'True', '...', '```', '//', '/*', '*/',
  '&quot;', '&#39;', '&amp;', '“', '”', '’', '`', '\u00a0', '\t', '\u0002', 'https://', 'f(', ');', '\\u00e9', '\\"', 'undefined', '😀',
] as const;

const mutate = (text: string): string => {
  const at = below(text.length + 1);
  const end = Math.min(text.length, at + 1 + below(3));
  switch (below(5)) {
  case 0: return text.slice(0, at);
  case 1: return text.slice(0, at) + text.slice(end);
  case 2: return text.slice(0, at) + oneOf(PIECES) + text.slice(at);
  case 3: return text.slice(0, at) + oneOf(PIECES) + text.slice(end);
  default: return text.replaceAll(oneOf(['"', ',', ':', ' ']), oneOf(PIECES));
  }
};
const written = (): string => {
  let text = below(3) === 0 ? oneOf(WRITTEN) : JSON.stringify(oneOf(VALUES), null, oneOf([0, 0, 2]));
  for (let times = below(4); times > 0; times -= 1) text = mutate(text);
  return text;
};

const repair = (text: string): string | null => {
  try {
    return jsonrepair(text);
  } catch (error) {
    // The package has no end with some texts, which the gateway takes as beyond
    // repair too.
    if (error instanceof RangeError || error instanceof Error && 'position' in error) return null;
    throw error;
  }
};
const texts = [...WRITTEN, ...Array.from({ length: Number(count) }, written)];
const vectors = texts.filter(text => text.isWellFormed()).map(text => [text, repair(text)]);
const out = file ?? resolve(here, '../../crates/libs/json-repair/tests/vectors.generated.json');
writeFileSync(out, `${JSON.stringify(vectors, null, 1)}\n`);
console.log(`wrote ${vectors.length} texts, ${vectors.filter(([, repaired]) => repaired === null).length} beyond repair, to ${out}`);
