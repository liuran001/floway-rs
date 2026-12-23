// Generates crates/gateway/contracts/tests/client-settings.generated.json:
// gateway/contracts/src/client-settings.ts parsing, serialization, layered
// resolution and Codex auto-approval matching.
//
//   FLOWAY_TS_DIR=$PWD/.tools/floway node --import ./scripts/golden/ts-loader.mjs scripts/golden/client-settings.mts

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

const cs = await import(pathToFileURL(join(tsDir, 'gateway/contracts/src/client-settings.ts')).href);

const attempt = (f: () => unknown) => {
  try {
    return { ok: f() ?? null };
  } catch (error) {
    return { error: (error as Error).message };
  }
};

const parseInputs: unknown[] = [
  {}, null, [], 'x', { bogus: 1 },
  { randomizeUpstreams: true }, { randomizeUpstreams: 'yes' },
  { openaiResponsesRetentionSeconds: 0 }, { openaiResponsesRetentionSeconds: 86400 }, { openaiResponsesRetentionSeconds: 86401 },
  { openaiResponsesRetentionSeconds: 315360000 }, { openaiResponsesRetentionSeconds: 315446400 }, { openaiResponsesRetentionSeconds: -86400 },
  { openaiResponsesRetentionSeconds: '86400' }, { openaiResponsesRetentionSeconds: 86400.5 },
  { earlyStreamResponse: true }, { earlyStreamResponse: { mode: 'all', value: false } }, { earlyStreamResponse: { mode: 'all', value: 1 } },
  { earlyStreamResponse: { mode: 'all', value: true, extra: 1 } }, { earlyStreamResponse: { mode: 'x' } },
  { earlyStreamResponse: { mode: 'per-protocol', protocols: {} } },
  { earlyStreamResponse: { mode: 'per-protocol', protocols: { openaiCompletions: true, openaiResponses: false } } },
  { earlyStreamResponse: { mode: 'per-protocol', protocols: { nope: true } } },
  { earlyStreamResponse: { mode: 'per-protocol', protocols: [] } },
  { earlyStreamResponse: { mode: 'per-protocol', protocols: {}, value: true } },
  { streamItemSerialization: 'always' }, { streamItemSerialization: 'never' },
  { openaiResponsesPingKeepAlive: false }, { openaiResponsesPingKeepAlive: 0 },
  { anthropicMessagesCacheTtl: '5m' }, { anthropicMessagesCacheTtl: '10m' },
  { codexAutoApprovalModels: [] }, { codexAutoApprovalModels: 'x' }, { codexAutoApprovalModels: ['ok', ''] },
  { codexAutoApprovalModels: ['  '] }, { codexAutoApprovalModels: ['('] }, { codexAutoApprovalModels: [')x('] },
  { codexAutoApprovalModels: ['a|b', 'gpt-5(\\.\\d+)?', '\u00a0x'] }, { codexAutoApprovalModels: [1] },
  { randomizeUpstreams: true, bogus: 2 },
];

const layerSets: unknown[] = [
  {},
  { global: { randomizeUpstreams: true } },
  { global: { randomizeUpstreams: true }, user: { randomizeUpstreams: false }, key: {} },
  { global: { earlyStreamResponse: { mode: 'all', value: true } } },
  { global: { earlyStreamResponse: { mode: 'all', value: true } }, user: { earlyStreamResponse: { mode: 'per-protocol', protocols: { anthropicMessages: false } } } },
  { user: { earlyStreamResponse: { mode: 'per-protocol', protocols: { openaiResponses: true } } }, key: { earlyStreamResponse: { mode: 'per-protocol', protocols: { geminiGenerateContent: true } } } },
  { user: { earlyStreamResponse: { mode: 'per-protocol', protocols: { openaiResponses: true } } }, key: { earlyStreamResponse: { mode: 'all', value: false } } },
  { global: { openaiResponsesRetentionSeconds: 86400, streamItemSerialization: 'always', anthropicMessagesCacheTtl: '1h', codexAutoApprovalModels: ['a'] }, key: { openaiResponsesPingKeepAlive: true, codexAutoApprovalModels: [] } },
];

const matchCases: [string[], string[]][] = [
  [['gpt-5', 'codex-auto-review'], ['codex-auto-review']],
  [['gpt-5', 'gpt-5.1'], ['gpt-5\\.\\d+', 'gpt-5']],
  [['gpt-5-mini'], ['gpt-5']],
  [['a', 'b'], ['x|b', 'a']],
  [[], ['a']],
  [['GPT-5'], ['gpt-5']],
];

const out = {
  parse: parseInputs.map(input => ({ input, result: attempt(() => cs.parseClientSettingsOverrides(input)) })),
  serialize: parseInputs.flatMap(input => {
    const parsed = attempt(() => cs.parseClientSettingsOverrides(input));
    return 'ok' in parsed ? [{ input: parsed.ok, serialized: cs.serializeClientSettingsOverrides(parsed.ok) }] : [];
  }),
  resolve: layerSets.map(layers => ({ layers, resolved: cs.resolveClientSettings(layers) })),
  match: matchCases.map(([slugs, patterns]) => ({ slugs, patterns, result: cs.matchCodexAutoApprovalModel(slugs, patterns) })),
};

const outFile = join(repoRoot, 'crates/gateway/contracts/tests/client-settings.generated.json');
writeFileSync(outFile, `${JSON.stringify(out, null, 1)}\n`);
console.log(`wrote ${out.parse.length} parse, ${out.resolve.length} resolve and ${out.match.length} match cases to ${outFile}`);
