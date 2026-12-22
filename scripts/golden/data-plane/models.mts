// The model lists: catalogs of upstreams that say more and less of their
// models, as each kind of client asks for them.

import { answerJson, chance, many, oneOf, pick, RATES, some, type Answer, type Model, type Suite } from './harness.mts';

type Any = any;

const someOf = <T,>(items: readonly T[], percent = 50) => items.filter(() => chance(percent));
const atLeastOne = <T,>(items: readonly T[]) => { const kept = someOf(items); return kept.length > 0 ? kept : [oneOf(items)]; };

const CHAT = ['openaiChatCompletions', 'openaiResponses', 'openaiResponses', 'anthropicMessages', 'geminiGenerateContent', 'openaiCompletions'];
const IMAGES = ['openaiImagesGenerations', 'openaiImagesEdits'];
const EFFORTS = ['minimal', 'low', 'medium', 'high', 'xhigh', 'max'];
const ODD_EFFORTS = ['none', 'ultra', 'persistent', 'disabled', 'deep', 'deeper', 'off'];
const effort = () => {
  const supported = [...atLeastOne(EFFORTS), ...chance(12) ? someOf(ODD_EFFORTS, 25) : [], ...chance(5) ? ['low'] : []];
  return { supported: chance(1) ? [] : supported, default: chance(94) ? oneOf(supported) : oneOf(['low', 'none', 'other']) };
};
const reasoning = () => some({
  effort: [70, effort],
  budget_tokens: [30, () => some({ min: [60, () => oneOf([0, 1024, 1024, 2048])], max: [60, () => oneOf([10_000, 32_000, 64_000])] })],
  adaptive: [30, () => chance(85)],
  can_disable: [50, () => chance(85)],
});
const generation = () => some({
  modalities: [60, () => ({ input: chance(2) ? ['audio'] : [...atLeastOne(['text', 'image']), ...chance(40) ? ['audio'] : []], output: chance(85) ? ['text'] : atLeastOne(['text', 'image']) })],
  image_detail_original: [50, () => chance(60)],
  reasoning: [75, reasoning],
});
const limits = () => some({
  max_output_tokens: [70, () => oneOf([8192, 64_000, 128_000, ...chance(3) ? [1024, 4000] : []])],
  max_context_window_tokens: [70, () => oneOf([128_000, 200_000, 999_999, 1_000_000, 1_000_000.5])],
  max_prompt_tokens: [40, () => oneOf([100_000, 272_000, 128_000.5])],
});
const TIERS = ['priority', 'flex', 'fast', 'scale'];
const pricing = () => ({
  entries: [
    { rates: chance(80) ? RATES : { ...RATES, input_cache_write_tokens: '0.000003125', output_tokens: '0.00000033333333333333333' } },
    ...someOf(TIERS, 25).map(serviceTier => ({ selector: { serviceTier }, rates: RATES })),
    ...someOf([200_000, 272_000, 32_000], 25).map(value => ({ selector: { inputTokens: { operator: oneOf(['gt', 'gte']), value } }, rates: { ...RATES, input_tokens: '0.000005' } })),
    ...chance(20) ? [{ selector: { serviceTier: 'priority', inputTokens: { operator: 'gt', value: 200_000 } }, rates: RATES }] : [],
  ],
});

const chatEndpoints = () => Object.fromEntries([...atLeastOne(CHAT), ...someOf(IMAGES, 6)].map(name => [name, {}]));
const IDS = [
  'gpt-6.3-astra', 'GPT-6-Sol', 'gpt-5.5', 'gpt-5.6-luna', 'codex-auto-review', 'gpt-daybreak-red-latest', 'openrouter/gpt-5.5/gpt-6.1-sol:free', 'vendor/llama:free', 'claude-opus-4-6', 'renamed', '文-1', 'a"b',
];
const CREATED = [1_700_000_000, 1_700_000_000.5, 0];
const vary = (model: Model) => ({
  ...some({
    limits: [85, limits], pricing: [60, pricing], display_name: [60, () => chance(97) ? `${model.id} name` : model.id], created: [40, () => oneOf(CREATED)],
    // Only ChatGPT's own are read.
    upstreamData: [40, () => some({ supportsDisabledReasoning: [70, () => chance(60)] })],
  }),
  ...model.kind === 'generation' && chance(85) ? { generation: generation() } : {},
  ...chance(25) ? { upstreamModelId: oneOf(['gpt-6.2-astra', 'gpt-5.5', 'x/gpt-6-luna']) } : {},
  options: some({ openaiResponsesPersistentEffort: [55, () => oneOf([{ preset: 'off' }, { preset: 'default' }, { preset: 'highest' }, { value: 'high' }, { value: 'max' }])] }),
});

const FORMS = ['unprefixed', 'prefixed'];
const prefix = () => {
  const addressable = atLeastOne(FORMS);
  return { prefix: oneOf(['a/', 'vendor/']), addressable, listed: atLeastOne(addressable) };
};
const rules = () => chance(50) ? {} : some({
  reasoning: [80, () => some({ effort: [40, () => oneOf(EFFORTS)], budget_tokens: [20, () => 2048], adaptive: [20, () => chance(60)], summary: [30, () => 'auto'] })],
  serviceTier: [30, () => 'flex'],
});

// --- Codex's own catalogs ---

const level = (effort: string) => ({ effort, description: chance(80) ? `The ${effort} one` : '' });
const LEVELS = ['none', ...EFFORTS, 'ultra', 'persistent'];
const entry = (slug: string) => ({
  slug, ...some({
    base_instructions: [40, () => 'Old instructions.'],
    display_name: [80, () => chance(90) ? `Codex ${slug}` : null],
    minimal_client_version: [60, () => oneOf(['0.144.0', '0.150.0', '0.177.0', null, ''])],
    context_window: [80, () => oneOf([272_000, null])],
    input_modalities: [85, () => ['text', ...someOf(['image', 'audio'], 40)]],
    supported_reasoning_levels: [90, () => someOf(LEVELS, 60).map(level)],
    default_reasoning_level: [80, () => oneOf([...EFFORTS, 'none', null])],
    multi_agent_version: [80, () => oneOf(['v2', 'v2', 'v1', null])],
    multi_agent_reasoning_effort: [70, () => oneOf([null, 'max', 'xhigh', 'ultra'])],
    service_tiers: [70, () => someOf(TIERS, 50).map(id => ({ id, name: `${id} of ${slug}`, description: 'd' }))],
    experimental_supported_tools: [60, () => oneOf<unknown>([[], ['clock', 'other'], [1, 'clock'], null])],
    model_messages: [85, () => chance(95) ? some({
      instructions_template: [90, () => `You are ${slug}.`], persistent_instructions: [50, () => oneOf(['Go on.', '', null])], persistent_turn_budget: [50, () => oneOf([{ turns: 3 }, null])],
    }) : null],
    opaque: [60, () => ({ b: 1, a: [null, 1.5, 'ü'] })],
  }),
});
const catalog = () => ({ models: [...someOf(IDS.slice(0, 6).map(id => id.toLowerCase()), 60), ...many(pick(3), () => 'llama'), 'renamed'].map(entry), etag: 'x' });
const VERSIONS = ['0.0.0', '0.0.0-dev', '0.140.2', '0.144.0', '0.145.0-alpha.1', '0.145.0', '0.150.0', '0.151.0', '0.176.9', '0.177.0-alpha.3', '0.177.0', '0.177.3', '0.200.1', '1.0.0'];
const codex = () => `${oneOf(['codex-tui', 'codex_cli_rs', 'Codex Desktop', 'codex_exec'])}/${chance(60) ? oneOf(VERSIONS) : `0.${oneOf([144, 145, 151, 176, 178, 190])}.${pick(20)}`}${oneOf(['', ' (Windows 11; x86_64)', ' x/1'])}`;

const AGENTS = ['pi/0.70.1', 'pi (win32)', 'omp/15.0.1'];
const OTHERS = [
  'claude-code/2.1.0', 'claude-code/2.1.0', 'typesafe-sdk/1.0', 'claude-cli/2.1.0', 'google-genai-sdk/1.30.0 gl-node/v22', 'x genai-py/0.8', 'genai-js', 'codex/1.2', 'pip/3', 'curl/8',
];
const ENDPOINTS = ['https://gw.example', 'https://gw.example/base/', 'HTTP://GW.example:80//', 'https://gw.example/?', 'gw.example', 'ftp://gw.example', 'https://u:p@gw.example', 'https://gw.example/?a=1', 'https://gw.example/#x', ''];
const PROVIDERS = ['floway', 'my.gateway-1', 'Upper', '', '-x', 'a'.repeat(64), 'a'.repeat(65), 'a b'];
const query = (percent: number) => {
  const encode = (value: string) => chance(80) ? encodeURIComponent(value) : value.replaceAll(' ', '+').replaceAll('#', '%23').replaceAll('&', '%26');
  const parts = [
    ...chance(percent) ? [`endpoint=${encode(chance(70) ? ENDPOINTS[pick(3)]! : oneOf(ENDPOINTS))}`] : [], ...chance(percent) ? [`provider=${encode(chance(70) ? PROVIDERS[pick(2)]! : oneOf(PROVIDERS))}`] : [],
    ...chance(6) ? ['endpoint=https://second.example'] : [], ...chance(6) ? ['other&x=%zz'] : [],
  ];
  return parts.length > 0 ? `?${parts.join('&')}` : '';
};

let made: Model[] | undefined;
export const models: Suite = {
  get models() {
    return made ??= [
      ...IDS.map(id => ({ id, kind: 'generation', endpoints: chatEndpoints() })),
      { id: 'painter', kind: 'generation', endpoints: chance(50) ? { openaiImagesGenerations: {} } : { geminiGenerateContent: {} }, generation: { modalities: { input: ['text'], output: ['image'] } } },
      { id: 'completer', kind: 'generation', endpoints: { openaiCompletions: {} } },
      { id: 'embed', kind: 'embedding', endpoints: { openaiEmbeddings: {} } }, { id: 'rank', kind: 'rerank', endpoints: { rerank: {} } },
    ];
  },
  vary: model => {
    const { generation: known, ...varied } = vary(model) as Any;
    return { ...varied, ...known !== undefined && model.generation === undefined ? { generation: known } : {}, endpoints: chance(75) || Object.keys(model.endpoints).length < 2 ? model.endpoints : chatEndpoints() };
  },
  rules,
  upstream: id => ({ ...id === 'u4' && chance(75) ? { kind: 'chatgpt' } : {}, ...chance(25) ? { modelPrefix: prefix() } : {}, ...chance(20) ? { disabledPublicModelIds: [oneOf(IDS)] } : {} }),
  aliases: () => ['fast', 'gpt-6.2-sol', 'renamed', 'team/gpt-5.5', '10'].filter(() => chance(60)).map(name => ({
    name, kind: 'generation', selection: oneOf(['first-available', 'random']), displayName: chance(40) ? `The ${name}` : null, visibleInModelsList: chance(90),
    targets: many(1 + pick(3), () => ({ target_model_id: chance(92) ? oneOf(IDS) : 'gone', rules: rules() })),
    announcedMetadata: chance(75) ? null : some({ limits: [60, limits], generation: [60, generation] }),
  })),
  digests: true,
  before: () => [
    ...chance(40) ? [`UPDATE upstreams SET enabled = ${chance(65) ? 1 : 0} WHERE id = '${oneOf(['u1', 'u2', 'u3', 'u4'])}'`] : [],
    ...chance(12) ? [`INSERT OR REPLACE INTO client_settings (scope, scope_id, settings_json, updated_at) VALUES ('global', 'global', '${JSON.stringify({ codexAutoApprovalModels: oneOf([['gpt-6.*', 'renamed'], ['codex-auto-review'], ['none', '.*luna'], []]) })}', 'x')`] : [],
  ],
  request: () => {
    const path = oneOf(['/v1/models', '/v1/models', '/models', '/v1beta/models', '/azure-api.codex/models']);
    const agent = oneOf([codex, codex, () => oneOf(AGENTS), () => oneOf(AGENTS), () => oneOf(OTHERS)])();
    const headers: [string, string][] = [['user-agent', agent], ...some({ x: [8, () => 'x'] }).x ? [['x-goog-api-client', oneOf(['google-genai-sdk/1.0 gl-python/3', 'gl-js genai-js/0.2', 'other/1'])]] as [string, string][] : []];
    if (chance(30)) headers.push(['host', oneOf(['gw.example', 'GW.example:8080', 'gw.example:80', '127.0.0.1:7777'])]);
    if (chance(20)) headers.push(['accept-encoding', oneOf(['gzip', 'deflate, gzip;q=0.5', 'gzip, deflate, br', 'gzip, deflate, br, zstd', 'identity', 'br;q=0'])]);
    if (chance(12)) {
      const id = chance(85) ? oneOf([...IDS, 'fast', 'alias', 'painter', 'embed']) : oneOf(['gone', 'models/', 'a%zz']);
      const named = chance(70) ? encodeURIComponent(id) : encodeURI(id);
      return { method: 'GET', path: `${oneOf(['/v1beta', '/v1'])}/models/${chance(25) ? 'models/' : ''}${named}`, headers };
    }
    return { method: 'GET', path: path + query(AGENTS.includes(agent) ? 45 : 5), headers };
  },
  answer: ({ url }): Answer => {
    if (!url.startsWith('https://raw.githubusercontent.com/')) throw new Error(`nobody asks ${url}`);
    if (chance(65)) return { ...answerJson(catalog()), ...chance(4) ? { fails: 'connection reset' } : {} };
    return oneOf<() => Answer>([() => answerJson('404: Not Found', 404), () => answerJson(oneOf(['null', '', '{"models":['])), () => ({ fails: 'fetch failed' })])();
  },
};
