// Generates crates/libs/json/tests/json-value.generated.json: JSON parsing and
// writing, and LazyText, as `libs/json/shared` does them.
//
//   FLOWAY_TS_DIR=$PWD/.tools/floway node --import ./scripts/golden/ts-loader.mjs scripts/golden/json-value.mts

import { execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { writeFileSync } from 'node:fs';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { flowayCommit } from '../floway.mjs';

const repoRoot = resolve(dirname(fileURLToPath(import.meta.url)), '../..');
const tsDir = process.env.FLOWAY_TS_DIR;
if (!tsDir) throw new Error('set FLOWAY_TS_DIR to a Floway checkout with installed dependencies');
const head = (dir: string) => execFileSync('git', ['-C', dir, 'rev-parse', 'HEAD'], { encoding: 'utf8' }).trim();
if (head(tsDir) !== flowayCommit) throw new Error('FLOWAY_TS_DIR is not at FLOWAY_COMMIT');

const json = await import(pathToFileURL(join(tsDir, 'libs/json/shared/src/index.ts')).href);

let seed = 7;
const pick = (n: number) => {
  seed = (Math.imul(seed, 1_103_515_245) + 12_345) >>> 0;
  return Math.floor((seed / 2 ** 32) * n);
};
const oneOf = <T,>(values: readonly T[]): T => values[pick(values.length)]!;

// ---- Texts to parse and write back.

const texts = [
  '', ' ', 'null', ' true\n', 'false\t', '\r"x"', 'nul', 'nulll', 'tru', 'True', 'undefined', 'NaN', '-', '+1', '.5', '1.', '01', '-01', '1e', '1e+', '1.5e3',
  '-0', '0', '-0.0', '0.0', '1.0', '1.50', '1E2', '1e2', '1e+2', '1E-2', '1e400', '-1e400', '1e-400', '0.000001', '0.0000001', '0.00000012', '123456789012345', '1234567890123456',
  '9007199254740993', '9007199254740992', '12345678901234567890', '1e21', '1000000000000000000000', '100000000000000000000', '0.1234567890123456', '0.30000000000000004', '5e-324', '1.7976931348623157e308',
  '0e0', '0E5', '-0e1', '123.4560', '100', '1e00', '1.7976931348623157e+308', '-1.5', '-123456789.125', '0.5', '10.05',
  '[]', '[ ]', '[1,]', '[,1]', '[1 2]', '[1', '[', ']', '{}', '{ }', '{,}', '{"a"}', '{"a":}', '{"a":1,}', '{"a":1', '{"a" 1}', '{a:1}', "{'a':1}", '{"a":1}}', '[1]x', '1 2',
  '{"a":1,"b":2,"a":3}', '{"a":{"a":[{"a":null}]}}', '{"":""}', '{"\\u0061":1,"a":2}', '{"__proto__":1,"constructor":2,"toString":3}',
  '"\\u00e9\\u20ac\\ud83d\\ude00"', '"\u00e9\u20ac\u{1f600}"', '"\\b\\f\\n\\r\\t\\/\\\\\\""', '"\\u0000\\u001f\\u007f\\u2028"', '"\\u000A"', '"\\u12"', '"\\u12G4"', '"\\x41"', '"\\', '"abc', '"a\nb"', '"a\tb"', '"a\u0000b"', '"\u007f\u2028"',
  '"\\ud83d"', '"\\ude00"', '"\\ud83dx"', '"\\ud83d\\u0041"', '"\\ud83d\\ud83d\\ude00"', '"\\ud83d\\ue000"', '"\\ud83d\\udfff"', '"\\uD83D\\uDE00"', '{"\\ud83d":"\\udbff\\udfff\\udfff\\ud800"}', '"\u{100000}\u{10ffff}"',
  '\ufeff1', '\u00a01', '\v1', '/*x*/1',
  `"${'x'.repeat(31)}\\n${'y'.repeat(33)}"`, `"${'x'.repeat(32)}"`, `"${'x'.repeat(63)}\u00e9"`, `"${'x'.repeat(40)}\u0001"`,
  `${'['.repeat(200)}${']'.repeat(200)}`,
];

const numberParts = () => `${oneOf(['', '', '-'])}${oneOf(['0', '1', '7', '42', '900', '123456', '123456789012', '99999999999999999'])}${oneOf(['', '', '.0', '.5', '.25', '.10', '.000001', '.0000005', '.123456789012'])}${oneOf(['', '', '', 'e5', 'E-3', 'e+22', 'e-9'])}`;
const stringText = () => `"${Array.from({ length: pick(6) }, () => oneOf(['a', 'Z', ' ', '\u00e9', '\u{1f600}', '\\n', '\\"', '\\\\', '\\u0007', '\\u00e9', '\\ud83d\\ude00', '/', "'", '{', ',']) ).join('')}"`;
const space = () => oneOf(['', '', '', ' ', '\n ']);
const valueText = (depth: number): string => {
  const kind = pick(depth > 3 ? 5 : 8);
  if (kind < 2) return numberParts();
  if (kind < 4) return stringText();
  if (kind === 4) return oneOf(['true', 'false', 'null']);
  const items = Array.from({ length: pick(4) }, () => valueText(depth + 1));
  if (kind < 6) return `[${space()}${items.join(`${space()},${space()}`)}${space()}]`;
  return `{${space()}${items.map(item => `${oneOf(['"a"', '"b"', '"key"', '"\\u0061"', stringText()])}${space()}:${space()}${item}`).join(`${space()},`)}${space()}}`;
};
for (let i = 0; i < 400; i++) texts.push(space() + valueText(0) + space());
// The same with one character dropped, doubled or replaced, mostly invalid.
for (let i = 0; i < 400; i++) {
  const text = [...valueText(1)];
  const at = pick(text.length);
  text.splice(at, pick(2), ...oneOf([[], [text[at]!], [oneOf(['"', ',', ':', '{', ']', '0', '.', 'e', '-', '\\', ' ', 'x', '\u0001'])]]));
  texts.push(text.join(''));
}

// Whether `value` holds a key or a string that `test` accepts.
const some = (value: unknown, test: (text: string, isKey: boolean) => boolean): boolean => {
  if (typeof value === 'string') return test(value, false);
  if (value === null || typeof value !== 'object' || json.isRawNumber(value)) return false;
  return Object.entries(value).some(([key, entry]) => (!Array.isArray(value) && test(key, true)) || some(entry, test));
};

const parsed = [...new Set(texts)].flatMap(text => {
  let value: unknown;
  try {
    value = json.parseJSONWithRawNumbers(text);
  } catch {
    return [{ text, error: true }];
  }
  // Departures: see docs/compat-contract.md.
  if (some(value, (text, isKey) => isKey && /^\d+$/.test(text))) return [];
  const written = new TextDecoder().decode(json.encodeJsonBody(value));
  if (written !== JSON.stringify(value)) throw new Error(`the TypeScript writers disagree on ${text}`);
  return [{ text, written }];
});

// ---- Texts cut off at any point, and the same garbled.

const partials = new Set(['', ' ', '"', '"a', '-', '1', '12 ', '1.', '1e', 'tru', 'true', 'nullx1', '}', ']', '{]', '[}', ',', ':', '\\', '{"a":1}}', '[1]]', '{"a":[1}', '{"a":1,"b":[1,2}', '{"a":"b" x"c":1', '{"a":fals\u00e9"b":1}', '[1 2]', '{"a":"\\\u00e9"', '\u00a0[1', '\u3000{"a":1']);
const wholes = [
  '{"path":"a\\"b\\\\","n":-1.50e+3,"on":true,"list":[1, 2.0,{"x":null}],"e":{},"s":"\u00e9\\u00e9\u{1f600}"}',
  '[[],["a","b"],{"k":[{"v":"\\\\"}]},0,-0,10, 1E5,false]',
  '{"a":{"b":{"c":"d","e":"f"}, "g" : [ "h" , {"i":"j"} ]},"a":1}',
  ...Array.from({ length: 24 }, () => valueText(0)),
];
for (const whole of wholes) for (let end = 0; end <= whole.length; end++) partials.add(whole.slice(0, end));
for (let i = 0; i < 600; i++) {
  const text = [...oneOf(wholes)];
  for (let edits = 0; edits <= pick(2); edits++) {
    text.splice(pick(text.length + 1), pick(3), ...oneOf([[], ['"'], [','], [':'], ['{'], ['}'], ['['], [']'], ['.'], ['e'], ['-'], ['\\'], [' '], ['x'], ['true'], ['\u00e9']]));
  }
  partials.add(text.slice(0, pick(2) ? undefined : pick(text.length + 1)).join(''));
}
const partial = [...partials].filter(text => text.isWellFormed()).flatMap(text => {
  let value: unknown;
  try {
    value = json.parsePartialJSONWithRawNumbers(text);
  } catch {
    return [{ text, error: true }];
  }
  if (some(value, (key, isKey) => isKey && /^\d+$/.test(key))) return [];
  return [{ text, written: JSON.stringify(value) }];
});

const strings = ['', 'plain', '"\\', '\b\t\n\f\r\u0000\u0001\u001f\u007f', '\u00e9\u20ac\u{1f600}\u2028', '\ud83d', 'a\ude00\ud83db', `${'x'.repeat(100)}"${'y'.repeat(100)}\n`].map(text => ({
  written: JSON.stringify(text),
  escapedByteLength: json.jsonEscapedStringUtf8ByteLength(text),
}));

// ---- LazyText. A chunk is a string or a blob; a blob names its file.

const bytesOf = (n: number) => Uint8Array.from({ length: n }, (_, i) => (i * 37 + 11) & 0xff);
const sha256 = (bytes: Uint8Array) => createHash('sha256').update(bytes).digest('hex');
const files: Record<string, string> = {};
type Blob = Record<string, unknown>;
const blob = (fileKey: string, bytes: Uint8Array, encoding: 'utf8' | 'base64-binary', over: Blob = {}): Blob => {
  files[fileKey] = json.encodeHex(bytes);
  const text = encoding === 'utf8' ? new TextDecoder('utf-8', { ignoreBOM: true }).decode(bytes) : json.encodeBase64(bytes);
  const textByteLength = encoding === 'utf8' ? bytes.byteLength : text.length;
  return { fileKey, encoding, rawByteLength: bytes.byteLength, textByteLength, jsonEscapedByteLength: json.jsonEscapedStringUtf8ByteLength(text), sha256: sha256(bytes), ...over };
};
const utf8 = (fileKey: string, text: string, over: Blob = {}) => blob(fileKey, new TextEncoder().encode(text), 'utf8', over);
const binary = (n: number, over: Blob = {}) => blob(`bin-${n}`, bytesOf(n), 'base64-binary', over);
const hello = utf8('hello', 'h\u00e9llo\n');
type Chunk = string | Blob;
const lazyOf = (chunks: Chunk[]) => json.createLazyText(chunks.map(chunk => (typeof chunk === 'string' ? { kind: 'inline', text: chunk } : { kind: 'blob', blob: chunk })));
const chunksOf = (value: unknown): Chunk[] | string =>
  typeof value === 'string' ? value : (value as { chunks: { text?: string; blob?: Blob }[] }).chunks.map(chunk => chunk.text ?? chunk.blob!);

const ropes: Chunk[][] = [
  [], [''], ['a', '', 'b'], [hello], ['', hello, ''], ['a', 'b', hello, 'c', '', 'd'], [hello, hello], [utf8('empty', '')], ['', utf8('empty', ''), ''], [utf8('empty', ''), hello],
  // Base64 across chunks.
  [binary(3)], [binary(4)], [binary(5)], [binary(6)], [binary(0)], ['AAAA', binary(3)], ['AAA', binary(3)], ['AA', binary(3), 'AA'], ['AA', binary(3), 'A='], ['AA', binary(3), 'B='], ['AA', binary(3), 'E='],
  ['A', binary(3), 'A=='], ['A', binary(3), 'g=='], ['A', binary(3), 'h=='], ['A', binary(3), '==='], [binary(3), 'AA=='], [binary(3), 'AE=='], [binary(3), 'AAB='], [binary(3), 'A==='], [binary(3), 'A=AA'], [binary(3), '===='], [binary(5), 'AAAA'], [binary(4), 'AAAA'], [binary(6), 'AAAA', binary(6)],
  ['AAA=', binary(3)], ['AAA', binary(3), '='], ['AAA', binary(5), '='], ['AAA', binary(6), '='], ['AA', binary(3), '=='], ['A A', binary(3), 'A'], ['A-A', binary(3), 'A'], ['AAA', binary(3), '\u00e9'], [binary(3), utf8('b64', 'AAAA')], [utf8('b64', 'AAAA')],
  [binary(3, { textByteLength: 8 })], [binary(5, { rawByteLength: 6 })], ['AAAA', binary(0)], ['AAA', binary(0), 'A'], [binary(3), 'AAAAAAA='], [binary(3), 'AAAAAAE='],
  // Data URLs.
  ['data:image/png;base64,', binary(3)], ['data:image/png;base64,AA', binary(3), 'AA'], ['DATA:Image/PNG;charset=x;;Base64,', binary(3)], ['data:image/png,', binary(3)], ['data:image/png;base64', binary(3), ','], [binary(3), 'data:image/png;base64,'],
  ['data:;base64,', binary(3)], ['data:image;base64,', binary(3)], ['data:image/;base64,', binary(3)], ['data:im age/png;base64,', binary(3)], ['data:image/png;base64;x,', binary(3)], ['data:image/png;xbase64,', binary(3)], ['data:a/b/c;base64,', binary(3)], ['xdata:image/png;base64,', binary(3)], ["data:!#$%&'*+-.^_`|~/x;base64,", binary(3)], ['data:image/png;a=\u00e9\n;base64,', binary(3)],
];
const plainUrls = ['', 'data', 'data:', 'data:,', 'data:image/png;base64,', 'data:image/png;base64,AAAA,BB', 'data:text/plain;base64,=', 'data:image/png;base64', 'data:image/png;base64;base64,x', 'data\u00e9:image/png;base64,x', 'd\u00e9ta:image/png;base64,x', '\u00e9\u00e9\u00e9,', 'data:image/(png);base64,x'];

const match = (value: unknown) => {
  const found = json.matchInlineDataUrlPrefix(value);
  return found === null ? null : { ...found, rest: chunksOf(found.rest) };
};
const lazy = ropes.map(chunks => {
  const value = lazyOf(chunks);
  return {
    chunks,
    created: chunksOf(value),
    empty: !json.isTextValueNonEmpty(value),
    base64Length: json.isLazyText(value) ? json.strictBinaryLazyBase64DecodedByteLength(value) : null,
    dataUrl: match(value),
    wrapped: chunksOf(json.concatTextValues('<a>', value, '', value)),
  };
});
const dataUrls = plainUrls.map(text => ({ text, dataUrl: match(text) }));

// ---- Unspilling. `{ $lazy: chunks }` stands for spilled text.

const isRope = (value: unknown): value is { $lazy: Chunk[] } => value !== null && typeof value === 'object' && '$lazy' in value;
const build = (value: unknown): unknown => {
  if (isRope(value)) return lazyOf(value.$lazy);
  if (Array.isArray(value)) return value.map(build);
  if (value !== null && typeof value === 'object') return Object.fromEntries(Object.entries(value).map(([key, entry]) => [key, build(entry)]));
  return value;
};
const unbuild = (value: unknown): unknown => {
  if (json.isLazyText(value)) return { $lazy: chunksOf(value) };
  if (Array.isArray(value)) return value.map(unbuild);
  if (value !== null && typeof value === 'object') return Object.fromEntries(Object.entries(value).map(([key, entry]) => [key, unbuild(entry)]));
  return value;
};
const store = { get: async (key: string) => (key in files ? json.decodeHex(files[key]!) : null) };
const attempt = async (run: () => Promise<unknown>) => {
  try {
    return { value: unbuild(await run()) };
  } catch (error) {
    return { error: (error as Error).message };
  }
};
const spilled = { $lazy: ['a', hello, 'b'] };
const invalid = blob('invalid', Uint8Array.of(0x61, 0xff), 'utf8');
const values: unknown[] = [
  null, 'x', 1.5, [], {}, { a: ['x', { b: null }] },
  { $lazy: [hello] }, spilled, { $lazy: [binary(5)] }, { $lazy: ['data:image/png;base64,', binary(6)] },
  { $lazy: [utf8('bom', '\ufeffx')] },
  { keep: spilled, text: spilled, nested: { text: ['x', spilled, { keep: spilled }], keep: [spilled] }, list: [spilled, { text: spilled }] },
  [spilled, 'x', { text: { deep: { keep: spilled } } }],
  { text: { $lazy: [utf8('missing', 'x', { fileKey: 'nowhere' })] } },
  { text: { $lazy: [utf8('size', 'size', { rawByteLength: 5 })] } },
  { text: { $lazy: [utf8('hash', 'hash', { sha256: '0'.repeat(64) })] } },
  { text: { $lazy: [binary(7, { textByteLength: 8 })] } },
  { text: { $lazy: [invalid] } },
];
const unspilled = [];
for (const value of values) {
  unspilled.push({
    value,
    contains: json.containsLazyText(build(value)),
    all: await attempt(() => json.unspillAllLazyText(build(value), store)),
    fields: await attempt(() => json.unspillLazyFields(build(value), store, (parent: Record<string, unknown>, key: string) => key === 'text' && !('skip' in parent))),
  });
}

const outFile = join(repoRoot, 'crates/libs/json/tests/json-value.generated.json');
writeFileSync(outFile, `${JSON.stringify({ parsed, partial, strings, files, lazy, dataUrls, unspilled }, null, 1)}\n`);
console.log(`wrote ${parsed.length} texts, ${partial.length} partial ones (${partial.filter(entry => 'error' in entry).length} invalid), ${lazy.length} ropes and ${unspilled.length} values to ${outFile}`);
