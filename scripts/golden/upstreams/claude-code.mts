import type { Answer, Sent } from '../data-plane/harness.mts';
import { chance, many, oneOf, some } from '../translate/random.mts';
import { ts } from '../translate/setup.mts';
import { mutated } from './mutate.mts';
import type { VendorCases } from './vendor.mts';

const { claudeCodeUpstreamRegistration } = await ts('../upstreams/claude-code/runtime/src/index.ts');
const { parseClaudeCodeQuotaHeaders } = await ts('../upstreams/claude-code/shared/src/index.ts');
const NOW = Date.UTC(2026, 0, 2, 3, 4, 5, 678);
const often = (made: () => unknown) => chance(88) ? made() : mutated(made());
const seconds = () => String(oneOf([NOW / 1000 - 60, NOW / 1000 + 90, NOW / 1000 + 7_200, 1767400000, 1767300000]));
const status = () => oneOf(['allowed', 'allowed', 'allowed_warning', 'rejected']);
const share = () => oneOf(['0.0', '0.42', '1', '1.02', 'NaN', '', ' 0.5 ', '1e-3']);

/** What Anthropic tells of the quota with an answer. */
export const quotaHeaders = (): [string, string][] => {
  const told = some({
    status: [90, status], reset: [80, seconds], fallback: [40, () => oneOf(['available', 'unavailable'])], 'fallback-percentage': [40, share], 'representative-claim': [60, () => oneOf(['five_hour', 'seven_day', 'seven_day_overage_included', 'x'])],
    '5h-status': [70, status], '5h-reset': [70, seconds], '5h-utilization': [70, share], '7d-status': [60, status], '7d-reset': [60, seconds], '7d-utilization': [60, share], '7d-surpassed-threshold': [30, () => oneOf(['true', 'false', '0.75', 'TRUE', ''])],
    'overage-status': [30, status], 'overage-reset': [20, seconds], 'overage-utilization': [15, share], 'overage-disabled-reason': [30, () => 'out_of_credits'],
  }) as Record<string, string>;
  return [
    ...Object.entries(told).map(([name, value]): [string, string] => [`anthropic-ratelimit-unified-${name}`, value]),
    ...chance(20) ? [['anthropic-ratelimit-requests-remaining', '7']] as [string, string][] : [],
  ];
};

const quotaSnapshot = () => {
  const data = parseClaudeCodeQuotaHeaders(new Headers(quotaHeaders()));
  return data === null ? null : { fetchedAt: NOW - 60_000, ...some({ modelId: [60, () => oneOf(['claude-opus-5', 'to-anthropicMessages'])] }), data };
};
const period = () => some({ utilization: [90, () => oneOf<unknown>([0, 12.5, 100, '7', null])], resets_at: [80, () => oneOf(['2026-01-02T08:00:00Z', '2026-01-09T10:11:12.123456+00:00', null])] });
const usage = () => some({
  five_hour: [90, period], seven_day: [90, period], seven_day_opus: [50, () => oneOf([null, period()])], seven_day_sonnet: [50, period], seven_day_x: [30, period],
  extra_usage: [40, () => ({ is_enabled: true, monthly_limit: oneOf([null, 5000]), used_credits: oneOf([0, 12.5]), utilization: oneOf([null, 3]) })],
  limits: [30, () => many(3, () => some({ kind: [90, () => oneOf(['session', 'weekly_all', 'weekly_scoped'])], group: [60, () => 'weekly'], percent: [90, () => oneOf([0, 41])], resets_at: [70, () => '2026-01-09T10:11:12Z'], scope: [50, () => ({ model: { id: null, display_name: 'Fable' } })] }))],
});
const LEFT = [-1, 60_000, 299_999, 300_000, 300_001, 3_600_000, 86_400_000, 30 * 86_400_000];
const ENDED = [['session_terminated', 'gone'], ['refresh_failed', 'Refresh token not found']];

/** What is kept of an account. */
export const state = (id = '', active = 90) => {
  const isOAuth = chance(75);
  const accessToken = chance(isOAuth ? 70 : 92) ? { token: `kept${id}`, expiresAt: NOW + oneOf(isOAuth ? LEFT : LEFT.slice(4)), refreshedAt: '2026-01-02T03:00:00.000Z' } : null;
  const [health, stateMessage] = chance(active) ? ['active'] : oneOf(ENDED);
  return {
    accounts: [{
      accountUuid: 'a-1', tokenKind: isOAuth ? 'oauth' : 'setup-token', refreshToken: isOAuth ? `refresh${id}` : null, state: health, ...stateMessage === undefined ? {} : { stateMessage }, stateUpdatedAt: '2026-01-01T00:00:00.000Z', accessToken,
      quotaSnapshot: chance(40) ? quotaSnapshot() : null, usageProbeSnapshot: chance(40) ? { fetchedAt: NOW - oneOf([0, 60_000, 3_600_000]), data: usage() } : null,
    }],
  };
};
export const config = () => ({
  accounts: [{ email: oneOf([null, 'a@example.com']), accountUuid: 'a-1', organizationUuid: oneOf([null, 'o-1']), subscriptionType: oneOf([null, 'pro', 'max', 'team', 'enterprise']), rateLimitTier: oneOf([null, 'default_claude_max_5x']) }],
});

const json = (status: number, body: unknown, headers: [string, string][] = []): Answer =>
  ({ status, headers: [['content-type', 'application/json'], ...headers], chunks: [typeof body === 'string' ? body : JSON.stringify(body)] });
const refusedToken = (): Answer => oneOf([
  () => json(400, { error: 'invalid_grant', error_description: 'Refresh token not found' }), () => json(401, { error: { code: oneOf(['invalid_client', 'other']), message: 'no such client' } }),
  () => json(400, { type: 'error', error: { type: 'invalid_request_error', message: 'Invalid request format' } }), () => json(403, { error: 'access_denied' }),
  () => json(429, { error: { type: 'rate_limit_error', message: 'Slow down.' } }, [['retry-after', '7']]), () => ({ status: 503, headers: [['content-type', 'text/html']], chunks: ['<html>'] }), () => ({ fails: 'fetch failed' }),
])();
const token = () => ({ token_type: 'Bearer', access_token: 'minted', expires_in: oneOf([28800, 3600, 60]), refresh_token: 'rotated', scope: 'user:inference user:profile', account: { uuid: 'a-1' } });

/** What an account is told that asks for a token or for its usage. */
export const told = ({ url }: Sent): Answer | undefined =>
  url.endsWith('/oauth/token') ? chance(75) ? json(200, often(token)) : refusedToken()
    : url.endsWith('/oauth/usage') ? json(chance(92) ? 200 : 429, chance(95) ? often(usage) : oneOf(['', 'nope', '[]'])) : undefined;

const MODELS = [
  'claude-opus-5-5', 'claude-opus-5', 'claude-opus-4-8', 'claude-opus-4-7', 'claude-opus-4-6', 'claude-sonnet-5-5', 'claude-sonnet-5', 'claude-sonnet-4-6', 'claude-haiku-5-5-20260915', 'claude-fable-5-2', 'claude-fable-5-1', 'claude-fable-5', 'claude-mythos-5-2',
  'claude-mythos-5-1', 'claude-mythos-5', 'claude-sonnet-4-5-20250929', 'claude-opus-4-5-20251101', 'claude-haiku-4-5-20251001', 'claude-opus-4-1-20250805', 'claude-new-1', 'claude-new-2-2025080', 'claude-new-3-20250805-20250805', '-20250805', '20250805',
];
const can = () => ({ supported: chance(75) });
const model = (id: string) => ({
  type: 'model', id, display_name: id.toUpperCase(), created_at: '2026-01-01T00:00:00Z', max_input_tokens: oneOf([200_000, 1_000_000]), max_tokens: 64_000,
  ...some({
    capabilities: [85, () => some({
      image_input: [80, can], pdf_input: [50, can], effort: [70, () => ({ ...some({ low: [80, can], medium: [60, can], high: [80, can], xhigh: [40, can], max: [40, can] }), supported: chance(85) })],
      thinking: [80, () => ({ supported: true, ...some({ types: [90, () => some({ enabled: [70, can], adaptive: [70, can], disabled: [50, can] })] }) })],
    })],
  }),
});
const listed = () => ({ data: MODELS.filter(() => chance(30)).map(model), has_more: false, first_id: null, last_id: null });

export const claudeCode: VendorCases = { registration: claudeCodeUpstreamRegistration, config, state: () => state(), whole: told, answer: () => often(listed) };
