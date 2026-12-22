import type { Answer, Sent } from '../data-plane/harness.mts';
import { chance, many, oneOf, some } from '../translate/random.mts';
import { ts } from '../translate/setup.mts';
import { mutated } from './mutate.mts';
import type { VendorCases } from './vendor.mts';

const { ollamaUpstreamRegistration } = await ts('../upstreams/ollama/runtime/src/index.ts');
const NAMES = ['deepseek-v4-pro:cloud', 'clef', 'gpt-oss:120b', 'gemma4', 'deepseek-v4-flash', 'mistral-large-3', 'nemotron-3-nano:30b', 'own'];
const time = () => oneOf(['2026-01-02T00:00:00Z', '2026-01-09T10:11:12.123456789Z', '2026-01-02T03:04:05+02:00', '2026-01-02']);
const usage = () => ({
  range: oneOf(['24h', '7d', '30d']), scope: 'account', from: time(), until: time(),
  totals: { request_count: oneOf([0, 12, 3.0]), ...some({ usage_usd: [70, () => oneOf([0, 1.25, 0.1])] }) }, ...some({ daily: [40, () => [{ day: '2026-01-01', n: 1 }]] }),
});
const window = () => ({ remaining_percent: oneOf([0, 42.5, 100]), resets_at: time() });
const balance = () => ({
  plan: 'pro', purchased: { balance_usd: oneOf([0, 5, 12.34]) },
  included: chance(50) ? { balance_usd: oneOf([0, 3.5]), allowance_usd: 20, period: { from: time(), until: time() } } : { session: window(), weekly: window() },
});
const account = () => ({ ID: 'x', ...some({ Name: [80, () => oneOf(['Ann', ''])], Email: [80, () => 'a@example.com'], Plan: [80, () => oneOf<unknown>(['free', '', 5])] }), Links: [] });
const often = (made: () => unknown) => chance(85) ? made() : mutated(made());
const told = (url: string) => url.endsWith('/api/usage') ? often(usage) : url.endsWith('/api/balance') ? often(balance) : url.endsWith('/api/me') ? often(account) : undefined;

/** The same without anything wrong. */
export const plainAnswer = ({ url }: Sent): unknown => url.endsWith('/api/usage') ? usage() : url.endsWith('/api/balance') ? balance() : undefined;

/** What an account is told of itself, in chunks as clients of the data plane get them. */
export const accountAnswer = ({ url }: Sent): Answer | undefined => {
  const body = told(url);
  if (body === undefined) return undefined;
  if (chance(10)) return { fails: 'fetch failed' };
  return { status: chance(85) ? 200 : 429, headers: [['content-type', 'application/json']], chunks: [Buffer.from(chance(95) ? JSON.stringify(body) : ' oops ').toString('base64')] };
};

const observation = () => ({ fetchedAt: Date.UTC(2026, 0, 2, oneOf([0, 3]), oneOf([0, 3, 4])), data: { usage: usage(), balance: balance() } });
const tag = () => ({ ...some({ name: [95, () => oneOf(NAMES)] }), modified_at: oneOf<unknown>(['2025-11-01T12:00:00.123456789-07:00', '2025-11-01T00:00:00Z', 'never', '', 5]), details: {} });
const shown = () => ({
  ...some({
    capabilities: [90, () => many(4, () => oneOf<unknown>(['completion', 'tools', 'thinking', 'vision', 'embedding', 'decision', '', 5]))],
    model_info: [90, () => ({ 'general.architecture': 'gptoss', 'general.context_length': 5, ...some({ 'gptoss.context_length': [70, () => oneOf<unknown>([131072, 0, '7', 2.5])], 'x.vision.context_length': [30, () => 77] }) })],
  }),
});
export const ollama: VendorCases = {
  registration: ollamaUpstreamRegistration,
  config: () => ({
    baseUrl: chance(80) ? oneOf(['https://ollama.com', ' http://127.0.0.1:11434/ ', 'https://o.example/base//']) : oneOf(['', 'ftp://x', 'ollama.com', 'https://']),
    ...some({ apiKey: [85, () => chance(90) ? ' key ' : oneOf<unknown>(['', ' ', null])], cloudUsage: [85, () => chance(85) ? true : oneOf([false, null])] }),
  }),
  state: () => chance(30) ? null : ({
    ...some({
      usageProbe: [80, () => ({ attemptedAt: oneOf([0, Date.UTC(2026, 0, 2, 3, 4), Date.UTC(2030, 0, 1)]), ...some({ observation: [70, () => chance(80) ? observation() : null], error: [50, () => oneOf([null, 'gone'])] }) })],
      account: [60, () => ({ fetchedAt: 5, ...some({ plan: [70, () => 'free'], name: [50, () => null], email: [50, () => 'a@example.com'] }) })],
    }),
  }),
  answer: ({ url }) => url.endsWith('/api/tags') ? often(() => ({ models: many(4, tag) })) : url.endsWith('/api/show') ? often(shown) : told(url),
};
