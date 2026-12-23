// Generates crates/libs/pricing/tests/vectors.generated.json from the
// TypeScript implementation (libs/pricing, big.js).
//
//   FLOWAY_TS_DIR=$PWD/.tools/floway node scripts/golden/pricing.mts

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
const p = await import(pathToFileURL(join(tsDir, 'libs/pricing/src/index.ts')).href);

const outcome = (fn: () => unknown) => {
  try {
    return { ok: fn() };
  } catch (error) {
    return { error: `${(error as Error).name}: ${(error as Error).message}` };
  }
};

const decimals = [
  '0', '-0', '+0', '0.0', '-0.00', '00', '007', '1', '+1', '-1', '1.50', '0.000001', '1e-6', '1E6', '1e+6', '2.5e3', '2.5e-3',
  '123.456', '-123.456', '1e400', '1e401', '1e-400', '1e-401', '', ' 1', '1.', '.5', 'abc', '1e', '0x10', '1_000',
  `1${'0'.repeat(399)}`, `1${'0'.repeat(400)}`, `0.${'0'.repeat(399)}1`, `0.${'0'.repeat(400)}1`, '9'.repeat(100), '9'.repeat(101),
  `${'9'.repeat(100)}000`, `1.${'0'.repeat(98)}1`, `${'1'.repeat(513)}`, '0e999', '0e400', '1.0000000000e2',
];
const pairs: [string, string][] = [
  ['0', '0'], ['-0', '0'], ['0', '-0'], ['-0', '-0'], ['1', '-1'], ['-1', '1'], ['0.1', '0.2'], ['1.5', '2.25'], ['-2.5', '0.5'],
  ['1000000', '0.000001'], ['3', '7'], ['2', '3'], ['1', '3'], ['-1', '3'], ['10', '4'], ['0.00000015', '1000000'], ['2.5', '1000000'],
  ['1', '7'], ['2', '7'], ['5', '9'], ['-5', '9'], ['1', '6'], ['123456789.987654321', '0.003'], ['1', '1e-400'], ['0', '5'], ['-0', '5'],
];
const tiers = [null, undefined, '', '  ', 'default', 'DEFAULT', ' Standard ', 'standard', 'priority', 'flex', ' priority ', 'Priority'];
const selectors = [
  undefined, {}, { serviceTier: 'priority' }, { serviceTier: '' }, { serviceTier: 3 }, { inputTokens: { operator: 'gt', value: 200000 } },
  { serviceTier: 'flex', inputTokens: { value: 128000, operator: 'gte' } }, { inputTokens: { operator: 'lt', value: 1 } },
  { inputTokens: { operator: 'gt', value: 0 } }, { inputTokens: { operator: 'gt', value: 1.5 } }, { inputTokens: { operator: 'gt', value: 2 ** 53 } },
  { inputTokens: { operator: 'gt', value: 1, extra: true } }, { inputTokens: 'gt' }, { inputTokens: [1] }, { region: 'us' },
];
const selectorKeys = ['{}', '{"serviceTier":"priority"}', '{"inputTokens":{"operator":"gt","value":200000}}', '{"inputTokens":{"value":200000,"operator":"gt"}}',
  '{"serviceTier":"priority","inputTokens":{"operator":"gt","value":1}}', '{"inputTokens":{"operator":"gt","value":1},"serviceTier":"priority"}', '[]', 'null', '{"x":1}'];

const base = { input_tokens: '0.000002', output_tokens: '0.000008' };
const catalogs = {
  empty: { entries: [] },
  base: { entries: [{ rates: base }] },
  tiered: {
    entries: [
      { rates: base },
      { selector: { serviceTier: 'priority' }, rates: { input_tokens: '0.000004', output_tokens: '0.000016' } },
      { selector: { inputTokens: { operator: 'gt', value: 200000 } }, rates: { input_tokens: '0.000003', output_tokens: '0.000012' } },
      { selector: { serviceTier: 'priority', inputTokens: { operator: 'gt', value: 200000 } }, rates: { input_tokens: '0.000006', output_tokens: '0.000024' } },
      { selector: { inputTokens: { operator: 'gte', value: 1000000 } }, rates: { input_tokens: '0.000005', output_tokens: '0.00002' } },
    ],
  },
  scopedOnly: { entries: [{ rates: base }, { selector: { serviceTier: 'flex', inputTokens: { operator: 'gt', value: 100 } }, rates: base }] },
  invalid: {
    entries: [
      { rates: {} },
      { rates: { input_tokens: '1.50' } },
      { rates: { input_tokens: '-1' } },
      { selector: { serviceTier: 'default' }, rates: base },
      { selector: { region: 'x' }, rates: base },
      { selector: { serviceTier: 'priority' }, rates: { input_tokens: '1' } },
      { selector: { serviceTier: 'priority' }, rates: base },
      { selector: { inputTokens: { operator: 'gt', value: 5 } }, rates: base },
      { selector: { serviceTier: 'p', inputTokens: { operator: 'gte', value: 5 } }, rates: base },
    ],
  },
  twoBases: { entries: [{ rates: base }, { selector: {}, rates: base }] },
};
const contexts = [
  {}, { serviceTier: 'priority' }, { serviceTier: 'flex' }, { inputTokens: 100 }, { inputTokens: 101 }, { inputTokens: 200000 }, { inputTokens: 200001 },
  { serviceTier: 'priority', inputTokens: 300000 }, { serviceTier: 'flex', inputTokens: 101 }, { inputTokens: 1000000 }, { serviceTier: null, inputTokens: 999999 },
];

const vectors = {
  metrics: p.BILLING_METRICS,
  decimals: decimals.map(value => ({
    value,
    parse: outcome(() => p.parseDecimalString(value)),
    nonNegative: outcome(() => p.parseNonNegativeDecimalString(value)),
    isZero: outcome(() => p.decimalStringIsZero(value)),
    toNumber: outcome(() => String(p.decimalStringToNumber(value))),
  })),
  arithmetic: pairs.map(([a, b]) => ({
    a, b,
    add: outcome(() => p.addDecimalStrings(a, b)),
    multiply: outcome(() => p.multiplyDecimalStrings(a, b)),
    divide: outcome(() => p.divideDecimalString(a, b)),
  })),
  tiers: tiers.map(tier => ({ tier: tier ?? null, billable: p.billableServiceTier(tier) })),
  selectors: selectors.map(selector => ({ selector: selector ?? null, key: outcome(() => p.canonicalPricingSelectorKey(selector)) })),
  selectorKeys: selectorKeys.map(key => ({ key, parsed: outcome(() => p.parsePricingSelectorKey(key)) })),
  catalogs: Object.entries(catalogs).map(([name, catalog]) => {
    const issues = p.collectModelPricingIssues(catalog).map((issue: Record<string, unknown>) => {
      const { error, ...rest } = issue;
      return { ...rest, message: (error as Error).message };
    });
    const priced = issues.length === 0
      ? contexts.map(context => ({ context, priced: p.priceRequest(catalog, context) }))
      : [];
    return { name, catalog, issues, priced };
  }),
  nullPricing: contexts.map(context => ({ context, priced: p.priceRequest(null, context) })),
  perMillion: p.perMillionTokenRates({ input_tokens: '2.5', output_tokens: '10', input_cache_read_tokens: '0.3', input_audio_seconds: '0.1' }),
};

const out = join(repoRoot, 'crates/libs/pricing/tests/vectors.generated.json');
writeFileSync(out, `${JSON.stringify({ source: `Floway ${head(tsDir)} libs/pricing`, ...vectors }, null, 1)}\n`);
console.log(`wrote ${out}`);
