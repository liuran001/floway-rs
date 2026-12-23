// Generates crates/gateway/data-plane/tests/sidecar.generated.json: sidecars as
// `createSidecarCodecFactory` seals them, and texts that are none. A client may
// bring back in its history what the Node server sealed.
//
//   FLOWAY_TS_DIR=$PWD/.tools/floway node --import ./scripts/golden/ts-loader.mjs scripts/golden/sidecar.mts [cases] [seed] [file]
//
// Other vectors go to a file of their own, which the Rust test reads if
// FLOWAY_SIDECAR_VECTORS names it.

import { writeFileSync } from 'node:fs';
import { join } from 'node:path';
import { pathToFileURL } from 'node:url';

import { parseJSONWithRawNumbers, repoRoot, ts } from './translate/setup.mts';

const [count = '60', seed = '7', file = join(repoRoot, 'crates/gateway/data-plane/tests/sidecar.generated.json')] = process.argv.slice(2);
const { createSidecarCodecFactory } = await import(pathToFileURL(join(process.env.FLOWAY_TS_DIR!, 'gateway/data-plane/src/pipelines/chat/common/lib/sidecar-codec.ts')).href);
const { SidecarTaggedValue } = await ts('translate/src/round-trip/codec.ts');

let state = Number(seed);
const random = () => {
  state = (state + 0x6d2b79f5) | 0;
  let t = Math.imul(state ^ (state >>> 15), 1 | state);
  t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
  return ((t ^ (t >>> 14)) >>> 0) / 2 ** 32;
};
const below = (n: number) => Math.floor(random() * n);
const pick = <T,>(items: readonly T[]): T => items[below(items.length)]!;
const times = <T,>(n: number, make: (index: number) => T): T[] => Array.from({ length: n }, (_, index) => make(index));

const bytes = (n: number) => Buffer.from(times(n, () => below(256)));
const SIZES = [0, 1, 5, 15, 16, 17, 21, 22, 23, 24, 30, 31, 32, 64, 255, 256, 257, 300];
const word = (n: number) => times(n, () => pick([...'abcdefghijklmnopqrstuvwxyz ABC0123-_+/=é漢😀'])).join('');
const text = () => pick<() => string>([
  () => word(pick(SIZES)),
  () => bytes(pick(SIZES)).toString('base64'),
  () => bytes(pick(SIZES)).toString('base64url'),
  () => `${bytes(20).toString('base64')}=`,
  () => `${word(3)}\ud800${word(3)}`,
  () => `\udc00`,
  () => 'A'.repeat(pick([20, 21, 22, 23, 24, 65_540])),
])();
const NUMBERS = ['0', '-0', '1', '-1', '23', '24', '255', '256', '65535', '65536', '4294967295', '4294967296', '-4294967296', '-4294967297', '9007199254740991', '9007199254740993', '1.5', '-0.1', '3.4028234663852886e38', '1e400', '1.0', '1E2', '1e21', '5e-324', '16777216.5', '0.10'];
const value = (depth: number): unknown => pick<() => unknown>([
  text, text, text,
  () => parseJSONWithRawNumbers(pick(NUMBERS)),
  () => pick([null, true, false]),
  () => depth > 3 ? null : times(pick([0, 1, 2, 3, 24]), () => value(depth + 2)),
  () => depth > 3 ? {} : Object.fromEntries(times(pick([0, 1, 2, 5, 25]), index => [`${word(pick([1, 4, 30]))}${index}`, value(depth + 1)])),
  () => new SidecarTaggedValue(65_536 + below(3), pick<() => unknown>([() => new Uint8Array(bytes(pick(SIZES))), text])()),
])();

const isRaw = (one: unknown) => (JSON as any).isRawJSON(one);
/** With marks for what JSON has no value for, as in translate.mts. */
const spell = (one: any): unknown => one instanceof SidecarTaggedValue ? { $tag: [one.tag, spell(one.value)] }
  : one instanceof Uint8Array ? { $bytes: Buffer.from(one).toString('hex') }
  : Array.isArray(one) ? one.map(spell)
  : one !== null && typeof one === 'object' && !isRaw(one) ? Object.fromEntries(Object.entries(one).map(([key, member]) => [key, spell(member)])) : one;

const SECRETS = ['0123456789abcdef'.repeat(4), 'f0'.repeat(32)];
const factories = SECRETS.map(createSidecarCodecFactory);
const cases = [];
for (let index = 0; index < Number(count); index++) {
  const secret = below(2), domain = below(3);
  const payload = value(0);
  const sealed: string = await factories[secret].codecFor(domain).encode(payload);
  const [read, elsewhere, stranger] = [await factories[secret].codecFor(domain).decode(sealed), await factories[secret].codecFor((domain + 1) % 3).decode(sealed), await factories[1 - secret].codecFor(domain).decode(sealed)];
  if (elsewhere !== undefined || stranger !== undefined) throw new Error('a sidecar was taken for another');
  cases.push({ secret, domain, payload: spell(payload), sealed, read: spell(read) });
}
const sealed = cases[0]!.sealed;
const strangers = ['', 'A', '!!!!', 'QUFB', sealed.slice(4), `${sealed.slice(0, -8)}AAAAAAAA`, 'A'.repeat(200)];
for (const stranger of strangers) if (await factories[0].codecFor(0).decode(stranger) !== undefined) throw new Error(`${stranger} was read`);
writeFileSync(file, `${JSON.stringify({ secrets: SECRETS, cases, strangers })}\n`);
console.log(`wrote ${cases.length} sidecars to ${file}`);
