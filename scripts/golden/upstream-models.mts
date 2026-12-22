// Generates crates/upstreams/core/shared/tests/upstream-models.generated.json:
// operator-authored model rows, each with one part replaced, as modelsField
// reads or refuses them; and what the endpoints make of modalities and options.
//
//   FLOWAY_TS_DIR=E:/floway node --import ./scripts/golden/ts-loader.mjs scripts/golden/upstream-models.mts
import { writeFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { pathToFileURL } from 'node:url';

import { chance, oneOf, pick, reseed } from './translate/random.mts';

const root = process.env.FLOWAY_TS_DIR ?? resolve(import.meta.dirname, '../../floway');
const load = (path: string) => import(pathToFileURL(resolve(root, path)).href);
const shared = await load('upstreams/core/shared/src/index.ts');
const { validateUpstreamPath, joinBaseAndPath } = await load('upstreams/core/shared/src/url.ts');
reseed(41);

const DELETED = '@deleted';
const bases = [
  {
    kind: 'generation', endpoints: { openaiResponses: {}, openaiImagesEdits: { a: 1 } }, display_name: 'M', limits: { max_output_tokens: 1.5, max_prompt_tokens: 3, max_context_window_tokens: 200000 },
    pricing: { entries: [{ rates: { input_tokens: '01.50', output_tokens: '2' } }, { selector: { serviceTier: 'flex', inputTokens: { operator: 'gt', value: 5 } }, rates: { input_tokens: '1', output_tokens: '1' } }] },
    generation: {
      modalities: { input: ['image', 'text', 'audio', 'text'], output: ['image', 'text'] }, image_detail_original: false,
      reasoning: { effort: { supported: ['low', 'high', 'low'], default: 'high' }, budget_tokens: { min: 1, max: 9 }, adaptive: true, can_disable: false },
    },
    opaqueBlobCompatibilityScope: { bindToUpstream: true, key: 'k' }, upstreamModelId: ' m ', publicModelId: '', optionOverrides: { stripPromptCacheKey: true, instructionRole: 'system' }, extra: 1,
  },
  { endpoints: { openaiImagesGenerations: {} }, generation: { modalities: { input: ['text'], output: ['image'] } }, upstreamModelId: 'i' },
  { endpoints: { rerank: {} }, rerankTarget: { protocol: 'jina-v1', path: ' /x ' }, upstreamModelId: 'r' },
  { endpoints: { decision: {}, openaiResponses: {} }, decisionTarget: { protocol: 'openai-decisions', path: '/d' }, upstreamModelId: 'd', limits: {} },
  { endpoints: { openaiEmbeddings: {} }, kind: 'generation', generation: {}, upstreamModelId: 'e' },
];
const values: unknown[] = [
  DELETED, null, 0, 1, -1, 1.5, '', ' ', 'x', 'none', 'NONE', 'high', '/a//b', '/a/./b', '/a/../b', `/${'a'.repeat(256)}`, 'generation', 'rerank', 'text', '1.50', true, false,
  [], {}, ['text'], ['image'], ['audio'], ['x', 1], { openaiResponses: {} }, { openaiImagesEdits: {} }, { rerank: {} }, { decision: {}, x: {} }, { entries: [] }, { extra: 1, other: 2 },
];
const pathsOf = (value: unknown, path: (string | number)[] = []): (string | number)[][] => [
  path, ...(value !== null && typeof value === 'object' ? Object.entries(value).flatMap(([key, child]) => pathsOf(child, [...path, Array.isArray(value) ? Number(key) : key])) : []),
];
const replaced = (base: unknown, path: (string | number)[], value: unknown) => {
  if (path.length === 0) return value;
  const copy = structuredClone(base) as any;
  const parent = path.slice(0, -1).reduce((at, key) => at[key], copy);
  if (value === DELETED && !Array.isArray(parent)) delete parent[path.at(-1)!];
  else parent[path.at(-1)!] = value;
  return copy;
};
const outcome = (f: () => unknown) => {
  try { return { ok: f() ?? null }; } catch (error) { return { error: (error as Error).message }; }
};
const rows: unknown[] = bases.map((base, at) => [at, [], null, outcome(() => shared.modelsField([base], 'Custom'))]);
bases.forEach((base, at) => {
  const extra = [['generation'], ['rerankTarget'], ['decisionTarget'], ['kind']].filter(([key]) => !(key! in base));
  for (const path of [...pathsOf(base).slice(1), ...extra]) {
    for (const value of values) rows.push([at, path, value, outcome(() => shared.modelsField([replaced(base, path, value)], 'Custom'))]);
  }
});

const ENDPOINTS = ['openaiCompletions', 'openaiChatCompletions', 'openaiResponses', 'anthropicMessages', 'geminiGenerateContent', 'openaiEmbeddings', 'openaiImagesGenerations', 'openaiImagesEdits', 'rerank', 'openaiAudioTranscriptions', 'decision'];
const reconciled = Array.from({ length: 400 }, () => {
  const endpoints = Object.fromEntries(ENDPOINTS.filter(() => chance(20)).map(key => [key, {}]));
  const generation = {
    ...(chance(85) ? { modalities: { input: ['text', 'image', 'audio'].filter(() => chance(60)), output: ['text', 'image'].filter(() => chance(60)) } } : {}),
    ...(chance(30) ? { image_detail_original: chance(50) } : {}),
  };
  const metadata = { kind: shared.kindForEndpoints(endpoints), endpoints, generation };
  return {
    endpoints, generation, kind: metadata.kind,
    reconciled: shared.reconcileGenerationForEndpoints(generation, endpoints) ?? null,
    violation: shared.validateOutputModalitiesForEndpoints(endpoints, generation.modalities?.output ?? []),
    output: shared.effectiveOutputModalities(metadata), chats: shared.modelSupportsTextChat(metadata),
  };
});

const SPECS = Object.entries(shared.UPSTREAM_OPTION_SPECS as Record<string, any>);
const valueOf = (spec: any) => spec.kind === 'boolean' ? chance(50) : spec.kind === 'enum' ? oneOf(spec.values)
  : chance(50) ? { preset: oneOf(spec.presets) } : { value: `v${pick(9)}` };
const layer = (percent: number) => Object.fromEntries(SPECS.filter(() => chance(percent)).map(([id, spec]) => [id, valueOf(spec)]));
const options = Array.from({ length: 60 }, () => {
  const [defaults, layers] = [layer(100), [layer(30), layer(20)]];
  return { defaults, layers, resolved: shared.resolveEffectiveOptions(defaults, [undefined, ...layers]) };
});
const paths = ['/a', ' /a ', '', 'a', '//', '/./', '/../x', '/..', 1, null, `/${'\u{1f600}'.repeat(128)}`, `/${'a'.repeat(255)}`].map(path => [path, validateUpstreamPath(path, 'path')]);
const joined = ['https://a', 'https://a/', 'https://a/b//', ''].map(base => [base, joinBaseAndPath(base, '/v1')]);

const file = resolve(import.meta.dirname, '../../crates/upstreams/core/shared/tests/upstream-models.generated.json');
writeFileSync(file, `${JSON.stringify({ bases, rows, reconciled, options, paths, joined })}\n`);
console.log(`${rows.length} rows, ${rows.filter((row: any) => row[3].ok).length} accepted`);
