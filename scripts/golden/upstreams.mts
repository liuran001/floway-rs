// Generates crates/gateway/app/tests/<vendor>.generated.json: records of
// upstreams, well formed and not, what their vendor asks when it lists their
// models, and what it makes of the answers and keeps of them.
//
//   FLOWAY_TS_DIR=$PWD/.tools/floway node --import ./scripts/golden/ts-loader.mjs scripts/golden/upstreams.mts <vendor> [cases] [seed] [file]

import { writeFileSync } from 'node:fs';
import { join } from 'node:path';

import type { Answer, Sent } from './data-plane/harness.mts';
import { chance, many, oneOf, pick, realize, reseed, some } from './translate/random.mts';
import { repoRoot, ts } from './translate/setup.mts';
import { azure } from './upstreams/azure.mts';
import { chatgpt } from './upstreams/chatgpt.mts';
import { cloudflare } from './upstreams/cloudflare.mts';
import { copilot } from './upstreams/copilot.mts';
import { custom } from './upstreams/custom.mts';
import { kimiCode } from './upstreams/kimi-code.mts';
import { ollama } from './upstreams/ollama.mts';
import { mutated } from './upstreams/mutate.mts';
import { vertex } from './upstreams/vertex.mts';
import { ENDPOINTS, type VendorCases } from './upstreams/vendor.mts';

type Any = any;
const shared = await ts('../upstreams/core/shared/src/index.ts');
const VENDORS: Record<string, VendorCases> = { custom, azure, cloudflare, ollama, vertex, 'kimi-code': kimiCode, chatgpt, copilot };
const [name = '', count = '150', seed = '7', file = join(repoRoot, `crates/gateway/app/tests/${name}.generated.json`)] = process.argv.slice(2);
const vendor = VENDORS[name];
if (vendor === undefined) throw new Error(`no such vendor: ${name}; there are ${Object.keys(VENDORS).join(', ')}`);
reseed(Number(seed));

let clock = Date.UTC(2026, 0, 2, 3, 4, 5, 678);
globalThis.Date = class extends Date {
  constructor(...args: Any[]) { super(...(args.length === 0 ? [clock] : args) as [Any]); }
  static override now() { return clock; }
} as Any;

const FAILURES: (() => Answer)[] = [
  () => ({ status: oneOf([400, 401, 403, 404, 429, 500, 503]), headers: [['content-type', 'application/json'], ['x-request-id', 'r']], chunks: ['{"error":{"message":"n\u00f6","n":1.0}}'] }),
  () => ({ status: 502, headers: [['content-type', 'text/html']], chunks: [oneOf(['<html>', '', 'x'.repeat(13_000)])] }),
  () => ({ fails: 'fetch failed' }), () => ({ status: 200, headers: [], chunks: [oneOf(['', 'nope', '[]', '{}', 'null', '{"data":5}', '{"data":'])] }),
];

const outcome = async (work: () => unknown) => {
  try {
    return { ok: await work() ?? null };
  } catch (error: Any) {
    return { error: error.message, ...(error.displayResponse ? { response: error.displayResponse } : {}) };
  }
};

const OPTIONS = Object.entries(shared.UPSTREAM_OPTION_SPECS as Record<string, Any>);
const options = (percent: number) => Object.fromEntries(OPTIONS.filter(() => chance(percent)).map(([id, spec]) => [
  id, spec.kind === 'boolean' ? chance(50) : spec.kind === 'enum' ? oneOf(spec.values) : { preset: oneOf(spec.presets) },
]));
const manualModel = () => {
  const names = ENDPOINTS.filter(() => chance(18));
  return {
    upstreamModelId: oneOf(['gpt-5', 'm', 'own', 'gpt-image-1']), endpoints: Object.fromEntries((names.length === 0 ? ['openaiResponses'] : names).map(key => [key, {}])),
    ...some({
      publicModelId: [30, () => `public-${pick(9)}`], display_name: [40, () => 'Mine'], limits: [40, () => ({ max_output_tokens: 7 })], pricing: [40, () => ({ entries: [{ rates: { input_tokens: '1', output_tokens: '2' } }] })],
      optionOverrides: [30, () => options(20)], opaqueBlobCompatibilityScope: [30, () => ({ bindToUpstream: false, key: 'k' })], generation: [20, () => ({ modalities: { input: ['text'], output: ['text'] } })],
    }),
    ...names.includes('rerank') && chance(70) ? { rerankTarget: { protocol: 'jina-v1', path: '/own' } } : {}, ...names.includes('decision') && chance(70) ? { decisionTarget: { protocol: 'openai-decisions' } } : {},
  };
};

const record = (config: unknown): Any => ({
  id: 'u1', kind: name, name: 'Up', enabled: chance(90), usageRefreshIntervalMinutes: oneOf([0, 5, 60]), sortOrder: 0, createdAt: '2026-01-01T00:00:00.000Z', updatedAt: '2026-01-01T00:00:00.000Z',
  config, state: vendor.state?.() ?? null, optionOverrides: options(8), disabledPublicModelIds: [], proxyFallbackList: [{ id: 'direct_fetch' }], modelPrefix: null, hue: 0,
});

const run = async () => {
  clock += oneOf([0, 1, 61_000, 3_600_000]);
  const config = vendor.config();
  const own = record(chance(30) ? mutated(config) : config);
  if (vendor.state !== undefined && chance(20)) own.state = (vendor.spoiled ?? mutated)(own.state);
  if (chance(2)) own.kind = 'gone';
  const next = { ...structuredClone(own), config: chance(50) ? structuredClone(config) : chance(50) ? vendor.config() : mutated(config) };
  const manual = many(oneOf([0, 0, 1, 3]), manualModel);
  let manualModels: Any[] = [];
  try { manualModels = shared.modelsField(manual, 'Custom'); } catch { manual.length = 0; }

  const stored = { ...structuredClone(own), version: 1 };
  const metrics: Any[] = [];
  const repo = {
    upstreams: {
      getById: async (id: string) => id === stored.id ? structuredClone(stored) : null,
      saveState: async (_: string, mutate: Any) => {
        const made = mutate(structuredClone(stored.state), stored.version);
        if (JSON.stringify(made) === JSON.stringify(stored.state)) return;
        stored.state = structuredClone(made);
      },
    },
    recordUpstreamMetric: async (...args: Any[]) => { metrics.push(args.slice(1)); },
  };
  let exchanges: { sent: Sent; answer: Answer }[] = [];
  const fetcher = async (input: Any, init: Any = {}) => {
    const body = init.body === undefined || init.body === null ? '' : await new Response(init.body).text();
    const sent: Sent = { url: String(input), method: init.method ?? 'GET', headers: [...new Headers(init.headers)] as [string, string][], body };
    const answer: Answer = chance(12) ? oneOf(FAILURES)() : vendor.whole?.(sent) ?? { status: 200, headers: [['content-type', 'application/json']], chunks: [realize(vendor.answer!(sent))] };
    exchanges.push({ sent, answer });
    if (answer.fails !== undefined) throw new TypeError(answer.fails);
    return new Response(new TextEncoder().encode(answer.chunks!.join('')), { status: answer.status!, headers: answer.headers! });
  };
  const asked = async (work: () => unknown) => {
    exchanges = [];
    const result = await outcome(work);
    return { result, exchanges, state: structuredClone(stored.state), metrics: metrics.splice(0) };
  };
  const { registration } = vendor;
  return {
    at: clock, record: own, next, manual,
    needsNetwork: await outcome(() => registration.requiresNetworkForModels?.(own) ?? registration.catalogMode !== 'local-manual'),
    same: await outcome(() => registration.sameRemoteConnection?.(own, next) ?? false),
    projected: await outcome(() => registration.projectManualModels?.(own, manualModels) ?? []),
    models: await asked(() => registration.getModels(own, { fetcher, repo, manualModels })),
    scheduled: registration.runScheduledTask === undefined ? null : await asked(() => registration.runScheduledTask({ ...own, state: stored.state }, { fetcher: async () => fetcher, repo })),
  };
};

const cases = [];
for (let at = 0; at < Number(count); at++) cases.push(await run());
const { registration } = vendor;
const facts = { kind: registration.kind, catalogMode: registration.catalogMode, defaultOptions: registration.defaultOptions };
const json = `{"facts":${JSON.stringify(facts)},\n"cases":[\n${cases.map(made => JSON.stringify(made)).join(',\n')}\n]}\n`;
writeFileSync(file, json);
console.log(`wrote ${cases.length} cases to ${file} (${json.length} bytes), ${cases.filter(made => 'ok' in made.models.result).length} of which list models, asking ${cases.reduce((sum, made) => sum + made.models.exchanges.length, 0)} times`);
