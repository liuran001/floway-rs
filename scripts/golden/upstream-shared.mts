// Generates crates/upstreams/core/shared/tests/upstream-shared.generated.json:
// the validators and normalizers of upstreams/core/shared that the gateway
// persists upstream rows through, and the option catalog itself.
//
//   FLOWAY_TS_DIR=$PWD/.tools/floway node --import ./scripts/golden/ts-loader.mjs scripts/golden/upstream-shared.mts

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

const shared = await import(pathToFileURL(join(tsDir, 'upstreams/core/shared/src/index.ts')).href);
const { UPSTREAM_OPTION_SPECS } = await import(pathToFileURL(join(tsDir, 'upstreams/core/shared/src/options.ts')).href);
const { normalizeUpstreamMetricIdentity } = await import(pathToFileURL(join(tsDir, 'upstreams/core/shared/src/metrics/identity.ts')).href);

const run = (f: (input: never) => unknown, inputs: unknown[]) => inputs.map(input => {
  try {
    return { input, ok: f(input as never) ?? null };
  } catch (error) {
    return { input, error: (error as Error).message };
  }
});

const prefix = (over: Record<string, unknown> = {}) => ({ prefix: 'or/', addressable: ['prefixed', 'unprefixed'], listed: ['prefixed'], ...over });

const vectors = {
  hue: run(shared.normalizeUpstreamHue, [0, 359, 360, -1, 1.5, 1e21, '1', null, true, [], {}]),
  kind: run(shared.assertUpstreamKind, ['openai', 'a-b-1', '0', '9x', '', '-a', 'A', 'a_b', 'a b', 'é', 'a\n']),
  disabled: run(shared.normalizeDisabledPublicModelIds, [
    [], ['b', ' a ', 'b', 'a', '', '  '], ['\ufeffx\u00a0', '\u0085x', 'x'], ['a', 1], ['a', null, true], [['a']], [{}], [false],
  ]),
  disabledWire: run(shared.parseDisabledPublicModelIdsWire, [[], ['a', ' a', 'b'], null, 'a', {}, ['a', 1]]),
  proxyFallback: run(shared.normalizeProxyFallbackList, [
    [], [{ id: ' p1 ' }, { id: 'p1', colos: ['x'] }, { id: '' }, { id: 'p2', colos: [' hkg', 'HKG', 'nrt', ' '] }],
    [{ id: 'direct_fetch', colos: [] }, { id: 'direct_connect', colos: [' '] }], [{ colos: ['straße', 'ŉ'], id: 'x' }],
  ]),
  modelPrefix: run(shared.normalizeModelPrefix, [
    null, prefix(), prefix({ extra: 1 }), 'x', 1, [], {},
    ...['or', '/', 'a//', 'a//b/', '/a/', 'a/b-c_d.e/', 'é/', 'a /', 'a/\n', 1, null, `${'a'.repeat(63)}/`, `${'a'.repeat(64)}/`].map(p => prefix({ prefix: p })),
    prefix({ addressable: [] }), prefix({ addressable: ['unprefixed'] }), prefix({ addressable: 'prefixed' }), prefix({ addressable: ['foo'] }),
    prefix({ addressable: [1] }), prefix({ addressable: [{ a: 'x' }] }), prefix({ addressable: undefined }), prefix({ listed: null }),
    prefix({ listed: ['prefixed', null] }), prefix({ listed: [], addressable: ['unprefixed', 'unprefixed'] }),
    prefix({ listed: ['prefixed', 'unprefixed', 'prefixed'] }), prefix({ listed: 'x', addressable: ['bad'] }),
  ]),
  directFallback: ['direct_fetch', 'direct_connect', 'direct', 'p1'].map(id => [id, shared.isDirectFallbackId(id)]),
  publicModelId: [
    { upstreamModelId: 'm' }, { upstreamModelId: 'm', publicModelId: ' p ' }, { upstreamModelId: 'm', publicModelId: ' \ufeff' }, { upstreamModelId: 'm', publicModelId: '' },
  ].map(model => [model, shared.publicModelId(model)]),
  metricIdentity: run(({ name, labels }: { name: unknown; labels: unknown }) => normalizeUpstreamMetricIdentity(name, labels), [
    { name: 'm', labels: {} }, { name: 'm', labels: { b: 1, a: 'x', c: null, B: true } }, { name: 'm', labels: { z: 1.0, 10: 2, 9: 1e21 } },
    { name: '', labels: {} }, { name: 'm', labels: [] }, { name: 'm', labels: null }, { name: 'm', labels: 'x' }, { name: 'm', labels: { '': 1 } },
    { name: 'm', labels: { a: [] } }, { name: 'm', labels: { a: {} } }, { name: 'm', labels: { '\u{1f600}': 1, '\uffff': 2 } },
  ] as never[]),
  optionSpecs: Object.entries(UPSTREAM_OPTION_SPECS as Record<string, Record<string, unknown>>).map(([id, { group: _group, ...spec }]) => [id, spec]),
  options: [] as unknown[],
};

const optionInputs: unknown[] = [
  {}, null, [], 'x', 1,
  { stripPromptCacheKey: true, instructionRole: 'system', emptyToolsToolChoiceNone: false },
  { stripPromptCacheKey: 'true' }, { instructionRole: 'user' }, { instructionRole: null }, { instructionRole: 1 },
  { nope: 1, stripPromptCacheKey: true, other: 2 }, { nope: 1, stripPromptCacheKey: 1 },
  ...[
    { preset: 'off' }, { preset: 'x' }, { preset: 1 }, { value: 'high' }, { value: ' ' }, { value: '\ufeff' }, { value: ' x ' }, { value: 1 },
    { preset: 'off', value: 'x' }, {}, { other: 1 }, null, 'off', ['off'],
  ].map(entry => ({ openaiResponsesPersistentEffort: entry })),
  ...Object.entries(UPSTREAM_OPTION_SPECS as Record<string, { kind: string; values?: string[] }>)
    .flatMap(([id, spec]) => spec.kind === 'enum' ? [...spec.values!, 'bogus'].map(v => ({ [id]: v })) : [{ [id]: true }, { [id]: 'bogus' }]),
];
vectors.options = optionInputs.map(input => {
  const [stored] = run(shared.normalizeOptionOverrides, [input]);
  const [wire] = run(shared.parseOptionOverridesWire, [input]);
  return { input, stored: { ...stored, input: undefined }, wire: { ...wire, input: undefined } };
});

const outFile = join(repoRoot, 'crates/upstreams/core/shared/tests/upstream-shared.generated.json');
writeFileSync(outFile, `${JSON.stringify(vectors, null, 1)}\n`);
console.log(`wrote ${Object.entries(vectors).map(([k, v]) => `${k} ${v.length}`).join(', ')}`);
