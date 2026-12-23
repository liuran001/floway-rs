// Generates crates/libs/json/tests/vectors.generated.json from the TypeScript
// implementation (libs/json/shared) and the Node.js runtime it relies on.
//
//   FLOWAY_TS_DIR=$PWD/.tools/floway node scripts/golden/json.mts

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
const json = await import(pathToFileURL(join(tsDir, 'libs/json/shared/src/index.ts')).href);

const attempt = (fn: () => Uint8Array | null) => {
  try {
    const bytes = fn();
    return bytes === null ? { null: true } : { hex: Buffer.from(bytes).toString('hex') };
  } catch (error) {
    return { error: (error as Error).name };
  }
};

const numberTokens = [
  '0', '-0', '0.0', '1', '-1', '1.0', '1.50', '100', '1e2', '1E2', '1e+2', '1e-7', '1.5e-7', '0.000001', '0.0000001',
  '123456789012345', '1234567890123456', '12345678901234567890', '9007199254740993', '0.1', '0.30000000000000004',
  '1e21', '1e20', '123e-20', '1.7976931348623157e308', '1e400', '-1e400', '5e-324', '2e-324', '3.14159265358979323846',
  '100000000000000000000', '1000000000000000000000', '0.5', '-0.0', '-0.5', '4.35', '1e-6', '1.0e-6', '255',
];

// What a JS number computed in code serializes as.
const computedNumbers = [0, -0, 1, 0.1, 0.2 + 0.1, 1 / 3, 1e21, 1e-7, 123456789.123, 2 ** 53, 2 ** 64, 5e-324, 1.7976931348623157e308, -2.5e-8, 100, 1e300];

const base64Inputs = [
  '', 'AA', 'AA==', 'AA=', 'AAA', 'AAA=', 'AAAA', 'AQ', 'AR', 'AR==', 'AQI', 'AQJ', 'A', 'A===', 'AA==AA', 'AA == ',
  ' A A A A ', '\tQUJD\n', 'QUJD\r\nREVG', 'QU JD', 'QUJD=', 'QUJDRA', 'QUJDRA==', '_-8', '+/8', '+/8=', '_-8=', '-_8',
  'aGVsbG8gd29ybGQ', 'aGVsbG8gd29ybGQ=', 'aGVsbG8\fgd29ybGQ=', 'aGVsbG8\u00a0gd29ybGQ=', '////', '____', 'AB=C', '=', '==',
];
const hexInputs = ['', '00', 'ff', 'FF', 'aBcD', 'abc', 'zz', '0x00', '00 ', '0123456789abcdef'];
const encodeInputs = ['', '00', 'ff', 'fbff', 'fbffbf', '00010203fbfffe', '68656c6c6f20776f726c64'];

const vectors = {
  numbers: numberTokens.map(token => {
    const parsed = json.parseJSONWithRawNumbers(`[${token}]`)[0];
    return {
      token,
      // What JSON.stringify writes after Floway's raw-number parse (always the token).
      rawRoundTrip: JSON.stringify(json.parseJSONWithRawNumbers(`[${token}]`)),
      // What JSON.stringify writes after a plain JSON.parse.
      plainRoundTrip: JSON.stringify(JSON.parse(`[${token}]`)),
      isRaw: json.isRawNumber(parsed),
      finite: json.readFiniteJsonNumber(parsed) ?? null,
    };
  }),
  computed: computedNumbers.map(value => ({ bits: Buffer.from(new Float64Array([value]).buffer).toString('hex'), json: JSON.stringify(value) })),
  base64: base64Inputs.map(input => ({
    input,
    forgiving: attempt(() => json.decodeForgivingBase64(input)),
    forgivingUrl: attempt(() => json.decodeForgivingBase64url(input)),
    canonical: attempt(() => json.decodeCanonicalBase64(input)),
    canonicalUrl: attempt(() => json.decodeCanonicalBase64url(input)),
  })),
  hex: hexInputs.map(input => ({ input, decoded: attempt(() => json.decodeHex(input)) })),
  encode: encodeInputs.map(hex => {
    const bytes = Uint8Array.from(Buffer.from(hex, 'hex'));
    return { hex, base64: json.encodeBase64(bytes), base64url: json.encodeBase64url(bytes), encodeHex: json.encodeHex(bytes) };
  }),
};

const out = join(repoRoot, 'crates/libs/json/tests/vectors.generated.json');
writeFileSync(out, `${JSON.stringify({ source: `Floway ${head(tsDir)} libs/json/shared on Node ${process.version}`, ...vectors }, null, 1)}\n`);
console.log(`wrote ${out}`);
