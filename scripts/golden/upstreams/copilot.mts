import type { Answer, Sent } from '../data-plane/harness.mts';
import { chance, many, oneOf, pick, some } from '../translate/random.mts';
import { ts } from '../translate/setup.mts';
import { mutated, VALUES } from './mutate.mts';
import type { VendorCases } from './vendor.mts';

type Any = any;
const { copilotUpstreamRegistration } = await ts('../upstreams/copilot/runtime/src/index.ts');
const DAY = 86_400_000;
const [GONE, , ...OTHERS] = VALUES;
// Members that are of another type fail TypeScript here and there, which no answer of Copilot's has.
const often = (made: () => unknown, percent = 90) => chance(percent) ? made() : chance(80) ? mutated(made(), [GONE]) : oneOf(OTHERS);

// What the token exchange waits before it asks again is not waited for here.
if (process.argv[1]!.endsWith('upstreams.mts')) {
  const wait = globalThis.setTimeout;
  globalThis.setTimeout = ((work: Any, delay?: number, ...more: Any[]) => wait(work, [1000, 2000, 4000].includes(delay ?? 0) ? 0 : delay, ...more)) as Any;
}

const RESETS = ['2026-02-01T00:00:00Z', '2026-02-01T00:00:00.000Z', '2026-02-01', '', ' ', 'soon'];
const amount = () => oneOf(['0', '0.0', '100.0', '97.1', '9719759.1', '-1', '10000000', '1e3', '', 'x', ' 7 ', 'Infinity', '0x10', '%35']);
/** What Copilot tells of the quotas with an answer. */
export const quotaHeaders = (): [string, string][] => ['chat', 'completions', 'premium_interactions', 'Premium_Models'].filter(() => chance(60)).map((id): [string, string] => {
  const isUnlimited = chance(30);
  const told = {
    ent: isUnlimited ? '-1' : chance(85) ? oneOf(['300', '10000000', '0', '2000']) : amount(), ov: chance(90) ? '0.0' : amount(), ovPerm: oneOf(['false', 'true', 'True']), rem: chance(80) ? '97.1' : amount(),
    rst: chance(70) ? '2026-02-01T00:00:00Z' : oneOf(RESETS), totRem: isUnlimited ? '-1' : chance(85) ? '291.3' : amount(),
  };
  const fields = Object.entries(told).filter(([name]) => chance(name === 'rst' ? 85 : 98)).map(([name, value]) => `${name}=${chance(70) ? encodeURIComponent(value) : value}`);
  return [`x-quota-snapshot-${id}`, chance(97) ? fields.join('&') : oneOf(['', 'ent=-2&ov=0&rem=1&totRem=1', 'none'])];
});

const bucket = () => some({
  entitlement: [95, () => oneOf([300, 0, 10_000_000, -1])], quota_remaining: [95, () => oneOf([291.3, 0, -5, -1])], overage_count: [70, () => oneOf([0, 1.5])], overage_permitted: [70, () => chance(50)], percent_remaining: [70, () => oneOf([97.1, 0])],
  unlimited: [70, () => chance(30)], quota_id: [40, () => 'x'],
});
const usage = () => some({
  access_type_sku: [70, () => oneOf(['copilot_enterprise_seat', 'free_limited_copilot', ''])], copilot_plan: [70, () => oneOf(['enterprise', 'individual', ''])], quota_reset_date_utc: [80, () => oneOf(RESETS)],
  quota_snapshots: [92, () => Object.fromEntries(['chat', 'completions', 'premium_interactions', 'constructor', 'prototype', ''].filter(id => chance(id === '' || id.endsWith('r') ? 10 : 60)).map(id => [id, bucket()]))], login: [50, () => 'ann'],
});

const json = (status: number, body: unknown, headers: [string, string][] = []): Answer =>
  ({ status, headers: [['content-type', 'application/json; charset=utf-8'], ...headers], chunks: [typeof body === 'string' ? body : JSON.stringify(body)] });
const refused = (): Answer => oneOf([
  () => json(401, { message: 'Bad credentials', documentation_url: 'https://docs.github.com/rest', status: '401' }, [['x-github-request-id', 'r']]), () => json(403, { error_details: { message: 'No access', notification_id: 'no_copilot_access' } }), () => json(404, { message: 'Not Found' }),
  () => json(429, 'slow down', [['retry-after', '7']]), (): Answer => ({ status: 400, headers: [['content-type', 'text/plain']], chunks: ['nope'] }), (): Answer => ({ status: 403, headers: [], chunks: [''] }),
])();
let minted = 0;
const token = (baseUrl: string) => ({
  token: `minted-${++minted};exp=1`, expires_at: Math.floor(Date.now() / 1000) + oneOf([1800, 1800, 1800, 61, 60, 0]), endpoints: { api: baseUrl, telemetry: 'https://telemetry.example' }, refresh_in: 1500, ...some({ chat_enabled: [50, () => true] }),
});
/** What an account is told that asks for a token. Failures that pass, which it waits for, are for `flaky` percent. */
export const tokenAnswer = (baseUrl: string, flaky: number): Answer =>
  chance(flaky) ? oneOf<Answer>([{ fails: 'fetch failed' }, json(503, { message: 'Unavailable' }), json(500, 'oops')])
    : chance(90) ? json(200, often(() => token(baseUrl), 95)) : chance(80) ? refused() : json(200, oneOf(['', '[]', 'null', '{"token":" "}', '{"token":"t","expires_at":1e999}']));

const CLAUDE = ['/v1/messages', '/chat/completions'];
const GPT = ['/responses', '/chat/completions', 'ws:/responses'];
const KNOWN: [string, string[] | undefined, string][] = [
  ...['claude-opus-4.7', 'claude-opus-4.7-1m-internal', 'claude-opus-4.7-high', 'claude-opus-4.7-xhigh', 'claude-opus-4.8', 'claude-opus-4.8-fast', 'claude-opus-4.8-1m', 'claude-haiku-4.5', 'claude-sonnet-4.5-20250929', 'claude-sonnet-4.5', 'claude-sonnet-4', 'claude-sonnet-5', 'claude-fable-5.2', 'claude-opus-5-fast', 'claude-new-line-6.1-high', 'claude-3.5-sonnet', 'claude-next-fast']
    .map((id): [string, string[] | undefined, string] => [id, CLAUDE, 'chat']),
  ...['gpt-5-mini', 'gpt-5.6-sol', 'gpt-5.6-sol-fast', 'gpt-5.6-sol-high', 'gpt-6.3-astra', 'gpt-5.3-codex', 'gpt-5.1-codex-mini', 'gpt-5.2', 'gpt-6-luna', 'o3', 'codex-next', 'mai-code-1-flash-picker'].map((id): [string, string[] | undefined, string] => [id, GPT, 'chat']),
  ...['gpt-4o', 'gpt-4o-2024-11-20', 'gpt-4o-2024-08-06', 'gpt-4o-mini-2024-07-18', 'gpt-4.1-2025-04-14', 'gemini-2.5-pro', 'gemini-3.1-pro-preview', 'grok-code-fast', 'grok-code-fast-1', 'own', 'raptor-mini', 'goldeneye', 'gpt-41-copilot'].map((id): [string, string[] | undefined, string] => [id, undefined, 'chat']),
  ['text-embedding-3-small', undefined, 'embeddings'], ['text-embedding-3-small-inference', ['/v1/embeddings'], 'embeddings'], ['gpt-image-2.5-flare', ['/v1/images/generations', '/v1/images/edits'], 'image'], ['trajectory-compaction', [], 'completion'],
  ['microsoft-decision-1', ['/v1/systemone'], 'decisions'], ['gpt-6-luna-decisions', ['/decisions'], 'decisions'], ['microsoft-decision-1.1', undefined, 'decisions'], ['microsoft-decision-1-1', ['/systemone', '/v1/systemone'], 'decisions'],
];
const EFFORTS = ['none', 'low', 'medium', 'high', 'xhigh', 'max'];
/** An entry of Copilot's catalog. */
export const rawModel = (id: string, endpoints: string[] | undefined, type = 'chat') => ({
  id, ...some({ name: [80, () => id.toUpperCase()], object: [70, () => 'model'], version: [70, () => `${id}-v`], vendor: [70, () => 'Vendor'], owned_by: [30, () => oneOf(['OpenAI', 'openai', 'anthropic'])], created: [20, () => 1761264000], display_name: [30, () => `Own ${id}`] }),
  ...endpoints === undefined ? {} : { supported_endpoints: endpoints },
  ...chance(4) ? {} : {
    capabilities: {
      type, family: id, ...some({
        limits: [92, () => some({ max_context_window_tokens: [80, () => oneOf([200_000, 1_000_000, 128_000])], max_prompt_tokens: [70, () => oneOf([128_000, 936_000])], max_output_tokens: [70, () => oneOf([64_000, 32_000])], vision: [40, () => ({ max_prompt_images: 5 })] })],
        supports: [92, () => some({
          vision: [70, () => chance(80)], reasoning_effort: [60, () => EFFORTS.filter(() => chance(50))], min_thinking_budget: [30, () => 1024], max_thinking_budget: [30, () => 32_000], adaptive_thinking: [30, () => chance(70)], streaming: [50, () => true],
        })],
      }),
    },
  },
});
const listed = () => {
  const data = KNOWN.filter(([,, type]) => chance(type === 'decisions' ? 5 : 16)).map(([id, endpoints, type]) => rawModel(id, chance(97) ? endpoints : oneOf([undefined, [], ['/messages'], ['/chat/completions', '/unknown'], ['/embeddings'], ['/images/edits']]), type));
  return { data: chance(80) ? data : data.reverse(), object: 'list' };
};

const quota = () => chance(97) ? { entitlement: 300, overage_count: 0, overage_permitted: false, percent_remaining: 97.1, quota_remaining: 291.3, unlimited: false } : oneOf<unknown>([{ entitlement: -1, unlimited: false }, { entitlement: 0, unlimited: true }, { entitlement: -3, unlimited: true }]);
/** What is kept of an account. */
export const state = (id = '', baseUrl = 'https://api.example', hasModels = true) => chance(20) ? null : ({
  knownModels: hasModels && chance(70) ? {
    fetchedAt: Date.now() - 1000, models: Object.fromEntries(many(3, () => KNOWN[pick(KNOWN.length - 4)]!).map(([name, endpoints, type]) => [name, { snapshot: rawModel(name, endpoints, type), lastSeenAt: Date.now() - oneOf([0, 3_600_000, DAY - 1, DAY, DAY + 1]) }])),
  } : null,
  copilotToken: chance(75) ? { token: `kept${id}`, expiresAt: Math.floor(Date.now() / 1000) + oneOf([1500, 1500, 1500, 90, 61, 60, -5]), baseUrl } : null,
  quotaSnapshot: chance(50) ? { fetchedAt: Date.now() - 1000, data: { observed_at: '2026-01-02T03:00:00.000Z', reset_at: null, quotas: { chat: quota() } } } : null,
  ...chance(80) ? { seat: chance(50) ? { fetchedAt: Date.now() - 1000, data: { observed_at: '2026-01-02T03:00:00.000Z', plan: 'enterprise', sku: null } } : null } : {},
});
export const config = (id = '1') => ({ githubHost: oneOf(['github.com', 'github.com', 'octo.ghe.com', ' Octo.GHE.com ']), githubToken: chance(95) ? `ghu-${id}` : ` ghu-${id} `, user: { login: 'ann', avatar_url: 'https://a.example/a.png', name: oneOf([null, 'Ann']), id: 7 } });

const told = ({ url }: Sent): Answer | undefined =>
  url.endsWith('/copilot_internal/v2/token') ? tokenAnswer(oneOf(['https://api.example', 'https://api.example/base', 'https://proxy.example']), 0)
    : url.endsWith('/copilot_internal/user') ? json(chance(92) ? 200 : 429, chance(95) ? often(usage) : oneOf(['', 'nope', '[]', '{}'])) : undefined;

const spoiled = (state: Any): unknown => {
  const known = JSON.stringify(state?.knownModels?.models);
  for (;;) {
    const made = mutated(state) as Any;
    if (known === undefined || JSON.stringify(made?.knownModels?.models) === known) return made;
  }
};
export const copilot: VendorCases = {
  registration: copilotUpstreamRegistration, config: () => config(), state: () => state(), spoiled, whole: told, answer: () => often(listed, 94),
};
