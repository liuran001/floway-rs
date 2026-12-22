// Listings of custom upstreams: OpenAI's, Anthropic's, Floway's and Gemini's.

import { ts } from '../translate/setup.mts';
import { chance, many, oneOf, some } from '../translate/random.mts';
import { ENDPOINTS, RULES, type VendorCases } from './vendor.mts';

const IDS = ['gpt-5', 'text-embedding-3-small', 'claude-sonnet-4-5', 'gemini-3-pro', 'gpt-image-1', 'dall-e-3', 'whisper-1', 'gpt-4o-transcribe', 'rerank-v3.5', 'bge-reranker-v2', 'nomic-embed-text', 'FLUX-Kontext', 'qwen3-embedding', 'tts-1', 'o3', 'm'];
const RATES = { input_tokens: '1.50', output_tokens: '2' };
const PRICING = [
  { entries: [{ rates: RATES }] }, { entries: [{ rates: { input_tokens: '0', output_tokens: '010.0' } }, { selector: { serviceTier: 'flex' }, rates: RATES }] }, { entries: [{ rates: {} }] }, { entries: [] }, { entries: [{ rates: RATES }], more: 1 },
  { entries: [{ rates: { ...RATES, requests: '1' } }] }, { entries: [{ rates: { input_tokens: 1.5 } }] }, { entries: [{ rates: RATES }, { rates: RATES }] }, 7, null, { entries: [{ rates: RATES, selector: null }] }, { entries: [{ rates: RATES, selector: {} }] },
];
const GENERATION = [
  { modalities: { input: ['text'], output: ['text'] } }, { modalities: { input: ['text', 'image'], output: ['image'] } }, { modalities: { input: ['text'], output: ['text', 'image'] }, image_detail_original: true }, {}, { modalities: { input: [], output: [] } }, 'x', null,
  { reasoning: { effort: { supported: ['low', 'high'], default: 'high' }, adaptive: true } }, { reasoning: { effort: { supported: ['low'], default: 'none' } } },
];
const model = () => ({
  id: chance(96) ? oneOf(IDS) : oneOf(['', 5, null]), object: 'model',
  ...some({
    created: [40, () => oneOf([1_700_000_000, 1.5, '5', null, 0])], created_at: [40, () => oneOf(['2026-01-02T03:04:05Z', '2024-02-29T00:00:00.999+08:00', '1969-12-31T23:59:59.5Z', '2025-01', 'soon', '', 7])],
    display_name: [40, () => oneOf(['M', '', 5])], name: [40, () => oneOf(['Name', ''])], owned_by: [40, () => oneOf(['acme', '', null])],
    limits: [35, () => oneOf([{ max_output_tokens: 100, max_context_window_tokens: 200_000 }, { max_prompt_tokens: 5 }, { max_output_tokens: '5' }, [], null, {}])], limit: [35, () => oneOf([{ context: 1000, output: 10, input: 990 }, { context: 1000 }, { output: 10 }, null])],
    pricing: [40, () => oneOf(PRICING)], kind: [35, () => oneOf(['generation', 'embedding', 'rerank', 'transcription', 'decision', 'chat', null])], generation: [40, () => oneOf(GENERATION)],
    opaqueBlobCompatibilityScope: [25, () => oneOf([{ bindToUpstream: false, key: 'k' }, { bindToUpstream: true }, { bindToUpstream: false }, { key: 'k' }, null, 'x'])],
  }),
});
const geminiModel = () => ({
  name: chance(94) ? `${oneOf(['models/', 'models/', ''])}${oneOf(IDS)}` : oneOf(['models/', '', null, 'models/models/x']),
  ...some({
    displayName: [60, () => oneOf(['G', ''])], inputTokenLimit: [60, () => oneOf([1_048_576, '5'])], outputTokenLimit: [60, () => 8192],
    supportedGenerationMethods: [70, () => oneOf([['generateContent', 'countTokens'], ['embedContent'], [], 'generateContent'])],
  }),
});
const entries = (make: () => unknown) => many(oneOf([0, 1, 3, 6]), () => chance(94) ? make() : oneOf([null, 5, []]));

const { customUpstreamRegistration } = await ts('../upstreams/custom/runtime/src/index.ts');
export const custom: VendorCases = {
  registration: customUpstreamRegistration,
  config: () => ({
    baseUrl: oneOf(['https://up.example', ' https://up.example/api/ ', 'http://up.example:8080/v1']), apiKey: oneOf([' key ', '']), endpoints: Object.fromEntries(ENDPOINTS.filter(() => chance(25)).map(name => [name, {}])),
    ingressHeadersRules: many(oneOf([0, 0, 1, 3]), () => chance(12) ? oneOf(RULES) : oneOf(RULES.slice(0, 3))),
    ...some({
      modelsFetch: [90, () => ({ enabled: chance(85), authStyle: oneOf(['bearer', 'x-api-key', 'x-goog-api-key']), ...some({ endpoint: [40, () => oneOf(['/v1beta/models', '/list?all=1', ' /models ', '', null])] }) })],
      openaiResponsesWebSocket: [50, () => chance(50)], openaiResponsesRetentionSeconds: [50, () => oneOf([0, 3600, 315_360_000, 3600, 1.0, 315_360_001])],
      pathOverrides: [40, () => some({ '/completions': [30, () => '/c'], '/responses': [30, () => ' /own/r '], '/v1beta/models': [30, () => '/g'] })],
    }),
  }),
  answer: () => chance(50)
    ? { data: entries(model), object: 'list', ...some({ has_more: [30, () => true], nextPageToken: [20, () => 'not of this protocol'] }) }
    : { models: entries(geminiModel), ...some({ nextPageToken: [30, () => oneOf(['p&2 ä', ''])], data: [20, () => entries(model)] }) },
};
