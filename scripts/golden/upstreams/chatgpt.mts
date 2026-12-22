import type { Answer, Sent } from '../data-plane/harness.mts';
import { chance, many, oneOf, some } from '../translate/random.mts';
import { ts } from '../translate/setup.mts';
import { mutated } from './mutate.mts';
import type { VendorCases } from './vendor.mts';

type Any = any;
const { chatgptUpstreamRegistration } = await ts('../upstreams/chatgpt/runtime/src/index.ts');
const NOW = Date.UTC(2026, 0, 2, 3, 4, 5, 678);
const often = (made: () => unknown) => chance(88) ? made() : mutated(made());
const plan = () => oneOf(['plus', 'plus', 'pro', 'team', 'free', 'Free ', 'enterprise']);

const share = () => oneOf(['0', '42', '100', '101.5', 'NaN', '', ' 7 ', '1e1']);
const minutes = () => oneOf(['300', '10080', '0', '', 'x']);
const at = () => oneOf([String(NOW / 1000 + 90), String(NOW / 1000 + 7_200), '1767400000', '0', '', '-5', '2026-01-02T08:00:00Z', 'soon']);
const after = () => oneOf(['90', '604800', '0', '', '1.5', 'x']);
/** What ChatGPT tells of the quota with an answer. */
export const quotaHeaders = (): [string, string][] => {
  const told = some({
    'active-limit': [70, () => oneOf(['codex', 'codex', 'codex_other', ' ', '__proto__'])], 'plan-type': [70, plan], 'primary-used-percent': [80, share], 'primary-window-minutes': [80, minutes], 'primary-reset-at': [60, at], 'primary-reset-after-seconds': [60, after],
    'secondary-used-percent': [60, share], 'secondary-window-minutes': [60, minutes], 'secondary-reset-at': [50, at], 'secondary-reset-after-seconds': [50, after], 'credits-has-credits': [50, () => oneOf(['true', 'False', 'TRUE', 'yes', ''])], 'credits-balance': [50, () => oneOf(['0', '12.5', '', 'x'])],
  }) as Record<string, string>;
  return Object.entries(told).map(([name, value]): [string, string] => [`x-codex-${name}`, value]);
};
const limit = () => some({ used_percent: [90, () => oneOf<unknown>([0, 12.5, 100, '7', null])], window_minutes: [80, () => oneOf<unknown>([300, 0, null])], reset_at: [80, () => oneOf<unknown>([1767400000, 0, null, 1767400000.5])] });
/** What a turn over a WebSocket is told beside its response. */
export const controlEvent = (): Any => chance(30) ? { type: oneOf(['codex.response.metadata', 'responsesapi.websocket_timing']), headers: { a: 1 } } : {
  type: 'codex.rate_limits', ...some({
    plan_type: [70, plan], metered_limit_name: [40, () => oneOf<unknown>(['Codex-Other', '', 5])], limit_name: [40, () => 'codex'], rate_limits: [85, () => some({ primary: [90, limit], secondary: [70, () => oneOf([null, limit()])] })],
    credits: [50, () => oneOf<unknown>([null, some({ has_credits: [80, () => oneOf<unknown>([true, 'x'])], balance: [80, () => oneOf<unknown>(['7.5', '', 3, null, 'x'])] })])],
  }),
};

const snapshot = () => ({
  fetchedAt: NOW - oneOf([0, 60_000, 3_600_000]),
  data: { observed_at: '2026-01-02T03:00:00.000Z', ...some({ active_limit: [80, () => 'codex'], plan_type: [80, plan], primary_used_percent: [80, () => 100], primary_reset_after_at: [70, () => '2026-01-02T08:00:00.000Z'], ratelimited_until: [30, () => '2026-01-02T05:00:00.000Z'] }) },
});
const LEFT = [-1, 60_000, 299_999, 300_000, 300_001, 3_600_000, 86_400_000, 30 * 86_400_000];
const ENDED = [['session_terminated', 'gone'], ['refresh_failed', 'invalid_grant'], ['refresh_failed']];

let configured: unknown = null;
/** What is kept of an account. */
export const state = (id = '', active = 90, account: unknown = chance(95) ? configured : 'other') => {
  const isRenewable = chance(80);
  const accessToken = chance(isRenewable ? 70 : 95) ? {
    token: `kept${id}`, expiresAt: chance(90) ? NOW + oneOf(isRenewable ? LEFT : LEFT.slice(4)) : null, refreshedAt: '2026-01-02T03:00:00.000Z', ...chance(50) ? { planType: plan(), ...chance(70) ? { planObservedAt: oneOf(['2026-01-01T03:00:00.000Z', '2026-01-02T03:01:00.000Z']) } : {} } : {},
  } : null;
  const [health, message] = chance(active) ? ['active'] : oneOf(ENDED);
  return {
    accounts: [{
      chatgptAccountId: account, refresh_token: isRenewable ? `refresh${id}` : null, state: health, ...message === undefined ? {} : { state_message: message }, state_updated_at: '2026-01-01T00:00:00.000Z', openaiDeviceId: `device${id}`, accessToken,
      quotaSnapshot: chance(40) ? Object.fromEntries(['codex', 'other'].filter(() => chance(70)).map(key => [key, snapshot()])) : null,
    }],
  };
};
export const config = (account: unknown = oneOf(['acc-1', 'acc-1', 'acc-1', null])) => {
  configured = account;
  return { accounts: [{ email: oneOf([null, 'a@example.com']), chatgptAccountId: account, chatgptUserId: oneOf([null, 'user-1']), planType: oneOf([null, plan()]) }] };
};

const json = (status: number, body: unknown, headers: [string, string][] = []): Answer =>
  ({ status, headers: [['content-type', 'application/json'], ...headers], chunks: [typeof body === 'string' ? body : JSON.stringify(body)] });
const refusedToken = (): Answer => oneOf([
  () => json(400, { error: oneOf(['invalid_grant', 'app_session_terminated', 'other']) }), () => json(401, { error: { code: oneOf(['invalid_grant', 'invalid_refresh_token', 'invalid_client', 'other']), message: 'no such client' } }),
  () => json(400, { error: { code: 'access_denied' }, detail: 'Denied' }), () => json(403, 'nope'), () => json(429, { error: { message: 'Slow down.' } }, [['retry-after', '7']]), () => ({ status: 503, headers: [['content-type', 'text/html']], chunks: ['<html>'] }), () => ({ fails: 'fetch failed' }),
])();
const segment = (value: unknown) => Buffer.from(JSON.stringify(value)).toString('base64url');
const idToken = () => chance(92) ? `${segment({ alg: 'none' })}.${segment(often(() => ({ email: 'a@example.com', ...some({ 'https://api.openai.com/auth': [90, () => ({ chatgpt_account_id: 'acc-1', ...some({ chatgpt_plan_type: [85, plan] }) })] }) })))}.s` : oneOf(['x', 'a.b.c', '', 'a.bnVsbA.c']);
let minted = 0;
const token = () => ({ access_token: `minted-${++minted}`, expires_in: oneOf([864_000, 3600, 60]), refresh_token: `rotated-${minted}`, scope: 'openid', ...some({ id_token: [75, idToken] }) });

const window = () => some({ used_percent: [97, () => oneOf([0, 12.5, 100])], limit_window_seconds: [97, () => oneOf([18_000, 604_800, 100])], reset_after_seconds: [50, () => 5], reset_at: [97, () => oneOf([1767400000, 0])] });
const limits = () => some({ allowed: [70, () => true], primary_window: [90, () => chance(90) ? window() : null], secondary_window: [70, () => chance(80) ? window() : null] });
const usage = () => some({
  plan_type: [85, plan], rate_limit: [92, () => chance(92) ? limits() : null], credits: [60, () => chance(80) ? some({ has_credits: [90, () => chance(50)], unlimited: [50, () => false], balance: [80, () => oneOf<unknown>(['0', '12.5', null, 3])] }) : null],
  additional_rate_limits: [40, () => chance(80) ? many(2, () => some({ limit_name: [80, () => 'Other'], metered_feature: [96, () => oneOf(['codex_other', 'codex_more'])], rate_limit: [90, limits] })) : null],
});

/** What an account is told that asks for a token or for its usage. */
export const told = ({ url }: Sent): Answer | undefined =>
  url.endsWith('/oauth/token') ? chance(75) ? json(200, often(token)) : refusedToken()
    : url.endsWith('/wham/usage') ? json(chance(92) ? 200 : 429, chance(95) ? often(usage) : oneOf(['', 'nope', '[]'])) : undefined;

const MODELS = [
  'gpt-6', 'gpt-5.9', 'gpt-5.8', 'gpt-5.7', 'gpt-5.6', 'gpt-5.5', 'gpt-5.4', 'gpt-5.4-mini', 'gpt-5.4-nano', 'gpt-5.4-pro', 'gpt-5.3-codex', 'gpt-5.3-codex-spark', 'gpt-5.2', 'gpt-5.2-codex', 'gpt-5.1-codex-max', 'gpt-5.1-codex-mini', 'gpt-5.1', 'gpt-5-codex', 'gpt-5-codex-mini', 'gpt-5', 'codex-auto-review', 'own',
  'gpt-6-sol', 'gpt-5.6-sol', 'gpt-5.6-terra', 'gpt-5.6-luna', 'gpt-5.5-pro',
];
const EFFORTS = ['none', 'minimal', 'low', 'medium', 'high', 'xhigh', 'max', 'ultra', 'persistent'];
const model = (slug: string) => {
  const efforts = EFFORTS.filter(() => chance(45));
  return {
    slug, display_name: slug.toUpperCase(), context_window: oneOf([272_000, 400_000]), ...some({
      max_context_window: [40, () => oneOf<unknown>([null, 400_000, 1_000_000])], input_modalities: [70, () => oneOf([['text'], ['text', 'image'], ['text', 'image', 'text'], ['text', 'audio', 'smell'], []])],
      supported_reasoning_levels: [85, () => efforts.map(effort => ({ effort, description: 'x' }))], default_reasoning_level: [60, () => oneOf(efforts.length === 0 ? ['medium'] : efforts)], use_responses_lite: [60, () => chance(50)], supports_image_detail_original: [40, () => chance(50)], visibility: [40, () => 'list'],
    }),
  };
};
// One that is not as it should be fails them all.
const listed = () => ({ models: MODELS.filter(() => chance(25)).map(model) });

export const chatgpt: VendorCases = { registration: chatgptUpstreamRegistration, config: () => config(), state: () => state(), whole: told, answer: () => often(listed) };
