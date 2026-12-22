// Usage, performance, request logs and the metrics of upstreams.

import { type Ask, chance, oneOf, pick, SESSIONS, type Suite } from './harness.mts';
import { spoiled, weighted } from './people.mts';

type Any = any;
const NOW = Date.UTC(2026, 0, 2, 4);
const KEYS = ['k-admin', 'k-user', 'k-user', 'k-dump', 'k-one', 'k-nobody', 'k-deleted', 'k-ghost'];
const MODELS = ['gpt-5', 'GPT-5', 'Claude', 'claude-2', 'émile', 'gpt-10'];
const UPSTREAMS = ['up-1', 'up-2', 'up-3', 'up-gone'];
const HOURS = ['2025-11-30T23', '2025-12-01T00', '2025-12-29T03', '2025-12-31T17', '2025-12-31T22', '2025-12-31T23', '2026-01-01T00', '2026-01-01T05', '2026-01-01T06', '2026-01-02T01', '2026-01-02T02', '2026-01-02T03', '2026-01-02T04', '2026-01-02T05'];
const where = () => ({ hour: oneOf(HOURS), keyId: oneOf(KEYS), model: oneOf(MODELS), upstream: oneOf(UPSTREAMS) });
const users: Record<string, number> = { 'k-admin': 1, 'k-nobody': 3, 'k-ghost': 6 };

const prepare = async (repo: Any) => {
  for (let at = 0; at < 120; at++) {
    await repo.usage.record({
      ...where(), upstream: oneOf([...UPSTREAMS, null]), pricingSelector: oneOf([{}, { serviceTier: 'flex' }]), requests: 1 + pick(9),
      metrics: [
        { metric: 'output_tokens', quantity: String(pick(5000)), unitPrice: oneOf(['0.00001', '0.000015', null]) },
        { metric: 'input_tokens', quantity: oneOf(['7', String(pick(100_000))]), unitPrice: oneOf(['0.00000125', '0.000003', null]) },
        ...(chance(30) ? [{ metric: 'input_audio_seconds', quantity: `${pick(60)}.${1 + pick(9)}`, unitPrice: '0.0001' }] : []),
      ],
    });
  }
  for (let at = 0; at < 60; at++) await repo.webSearchUsage.record({ backend: oneOf(['tavily', 'jina', 'microsoft-web-iq']), keyId: oneOf(KEYS), action: oneOf(['search', 'fetch_page']), hour: oneOf(HOURS), requests: 1 + pick(5) });
  for (let at = 0; at < 160; at++) {
    const dimensions = { ...where(), operation: oneOf(['chat', 'chat', 'embeddings']), runtimeLocation: oneOf(['HKG', 'unknown']) };
    if (chance(10)) await repo.performance.recordZeroOutputError(dimensions);
    else if (chance(10)) await repo.performance.recordNeutral(dimensions);
    else await repo.performance.recordSample({ ...dimensions, ttftMs: oneOf([pick(400), pick(4000), pick(400_000)]), ...(chance(75) ? { tpotUs: oneOf([pick(3000), pick(60_000), pick(20_000_000)]) } : {}), success: chance(80) });
  }
  for (let at = 0; at < 90; at++) {
    const keyId = oneOf(KEYS);
    const createdAt = NOW - pick(oneOf([60_000, 86_400_000, 100 * 86_400_000]));
    const model = oneOf([...MODELS, null]);
    const costs = oneOf([[null, null], [1_500_000_000, '1.5'], [12, '0.000000012']]);
    await repo.requestLogs.insert({
      id: `log-${String(at).padStart(3, '0')}`, startedAt: createdAt - pick(9000), createdAt, userId: users[keyId] ?? 2, keyId, upstreamId: oneOf([...UPSTREAMS, null]), method: 'POST', path: oneOf(['/v1/chat/completions', '/v1/messages']), operation: oneOf(['chat', 'embeddings', 'count_tokens']),
      requestedModel: model, model: oneOf([model, 'gpt-5']), targetApi: oneOf(['openaiResponses', null]), isStream: chance(50), status: oneOf([200, 200, 429, 500, null]), outcome: oneOf(['ok', 'ok', 'upstream_error', 'gateway_error', 'aborted']), durationMs: pick(60_000),
      ttftMs: oneOf([null, 120, 33.25]), tpotUs: oneOf([null, 8000, 1234.5]), inputTokens: pick(10_000), outputTokens: pick(500), cacheReadTokens: pick(50), cacheWriteTokens: pick(9), cacheWrite1hTokens: pick(3), costNanodollars: costs[0], costUsd: costs[1],
      usageDetail: oneOf([null, { metrics: [{ metric: 'input_tokens', quantity: '5', unitPrice: null, cost: null }] }]), errorSummary: oneOf([null, 'Rate limited: né']), adminMeta: oneOf([null, { clientIp: '1.2.3.4', runtimeLocation: 'HKG', requestBytes: 5, responseBytes: 6, failoverAttempts: [{ upstreamId: 'up-2', status: 500, error: 'x' }] }]), hasDump: chance(30),
    });
  }
  for (let at = 0; at < 60; at++) await repo.upstreamMetrics.record({ upstreamId: oneOf(['up-1', 'up-2']), name: oneOf(['quota', 'balance']), labels: oneOf([{}, { window: '5h' }]), value: oneOf([1, 0.25, 99]), timestamp: 1_767_300_000 + pick(20_000) });
};

const everyone = () => oneOf([SESSIONS.admin!, SESSIONS.user!, SESSIONS.user!, SESSIONS.user!, SESSIONS.careful!, SESSIONS.nobody!, SESSIONS.key!]);
const query = (path: string, fields: Record<string, () => unknown>, percent: Record<string, number> = {}): Ask => {
  const given = Object.entries(fields).flatMap(([name, value]) => {
    if (!chance(percent[name] ?? 30)) return [];
    const made = value();
    return (Array.isArray(made) ? made : [made]).map(one => [name, String(one)]);
  });
  return { path: `${path}?${new URLSearchParams(given)}`, as: everyone() };
};
const range = {
  start: () => chance(94) ? oneOf(['2025-11-30T23', '2025-12-01T00', '2025-12-31T17', '2026-01-01T00', '2026-01-02T01', '2026-01-02T03']) : oneOf(['', '2026-01-01', '2026-02-30T00', 'x', '2026-01-02T09']),
  end: () => chance(94) ? oneOf(['2026-01-02T05', '2026-01-02T05', '2026-01-02T04', '2026-01-02T06', '2026-01-03T00', '2026-02-01T00']) : oneOf(['', '2025-12-01T00', '2025-01-02T24']),
};
const always = { start: 98, end: 98, view: 97, format: 97 };
const some = (values: string[]) => () => chance(60) ? oneOf(values) : [oneOf(values), oneOf(values), ...(chance(20) ? [''] : [])];
const overview = (buckets: string[]) => ({
  ...range, bucket: () => chance(96) ? oneOf(buckets) : oneOf(['0d', '3h', '']), timezone: () => chance(94) ? oneOf(['Asia/Shanghai', 'America/New_York', 'Asia/Kathmandu', 'europe/berlin', 'UTC', 'Asia/Calcutta', '+05:30', '-0330', 'Pacific/Kiritimati', 'EST5EDT']) : oneOf(['Mars/X', '', '+25']),
  timezone_offset_minutes: () => chance(94) ? oneOf([0, -480, 300, -345, 90.5, '']) : oneOf([1441, 'x', 'Infinity']),
  filter_model: some(MODELS), filter_user_id: some(['1', '2', '2', '3', '6', '99']), filter_key_id: some(['k-user', 'k-dump', 'k-deleted', ...(chance(10) ? ['k-admin', 'k-x'] : [])]),
});
const cursor = () => chance(90) ? oneOf(['2026-01-02T03', '2026-01-02T02', '2026-01-02T01', '2025-12-31T17', '2026-01-01T12', '2026-01-02T04']) : oneOf(['', 'x', '2026-13-01T00', '2026-01-02T031']);
const FIXED = ['hour', '2h', '4h', '6h', '8h', '12h', 'day', 'week', '1d', '3d', '30d', '90071992547d'];
const rare = { filter_model: 12, filter_upstream: 12, filter_user_id: 12, filter_key_id: 12, filter_operation: 10, filter_runtime_location: 10 };
const logs = {
  view: () => oneOf(['all', 'self', 'x']), start_ms: () => oneOf([NOW - 86_400_000, NOW - 3_600_000, NOW - 91 * 86_400_000, 0, 'x', '1e3', '-1']), end_ms: () => oneOf([NOW, NOW - 1000, NOW + 86_400_000, NOW - 86_400_000 * 2]), user_id: () => oneOf([1, 2, 3, 99, 0]), key_id: () => oneOf(['k-user', 'k-nobody', 'k-ghost', 'x', '']),
  upstream_id: () => oneOf(['up-1', 'x']), model: () => oneOf(['gpt', ' GPT-5 ', 'É', '%', '_']), operation: () => oneOf(['chat', 'embeddings', 'images', 'x']), outcome: () => oneOf(['ok', 'aborted', 'x']), failures: () => oneOf(['true', 'false', '1']), q: () => oneOf(['log-00', 'rate', 'Größe', 'up up-1', '1.2.3.4', '429', ' ', 'user']),
  before: () => oneOf(['log-040', 'log-089', 'x', '']), page: () => oneOf([1, 2, 3, 0]), limit: () => oneOf([5, 20, 200, 201]), include_facets: () => oneOf(['true', 'true', 'false']),
};
const few = { view: 30, start_ms: 25, end_ms: 15, user_id: 10, key_id: 10, upstream_id: 6, model: 12, operation: 10, outcome: 10, failures: 10, q: 15, before: 10, page: 15, limit: 40 };

export const monitoring: Suite = {
  prepare,
  request: async world => await weighted<() => Promise<Ask> | Ask>([
    [14, () => query('/api/token-usage', { ...range, view: () => oneOf(['all-by-user', 'all-by-user', 'self-by-key', 'x']), key_id: () => oneOf(['k-user', 'k-deleted', 'k-admin', '']), include_key_metadata: () => oneOf([1, 0]), include_user_metadata: () => oneOf([1, 1, 0]) }, { ...always, key_id: 20, include_key_metadata: 60, include_user_metadata: 60 })],
    [10, () => query('/api/search-usage', { ...range, view: () => oneOf(['all-by-user', 'self-by-key']), backend: () => oneOf(['tavily', 'jina', 'x', '']), key_id: () => oneOf(['k-user', 'k-deleted', 'k-admin', '']), include_key_metadata: () => oneOf([1, 0]), include_user_metadata: () => oneOf([1, 0]) }, { ...always, key_id: 20, include_key_metadata: 60, include_user_metadata: 60 })],
    [22, () => query('/api/token-usage/overview', { ...overview([...FIXED, 'month', 'year', 'all']), filter_upstream: some(['upstream:up-1', 'upstream:up-2', 'none', 'upstream:up-gone']), format: () => 'fixed-buckets', group_by: () => oneOf(['keyId', 'userId', 'model', 'upstream', ...(chance(5) ? ['x'] : [])]), cursor }, { ...always, ...rare, bucket: 90, group_by: 80, cursor: 40 })],
    [18, () => query('/api/performance/overview', { ...overview([...FIXED, 'month', 'year', 'all']), filter_upstream: some(['up-1', 'up-2', 'up-gone']), filter_operation: some(['chat', 'embeddings']), filter_runtime_location: some(['HKG', 'x']), group_by: () => oneOf(['keyId', 'userId', 'model', 'upstream', 'operation', 'runtimeLocation']) }, { ...always, ...rare, bucket: 90, group_by: 80, timezone: 60 })],
    [22, () => query('/api/performance/overview', { ...overview([...FIXED, ...(chance(10) ? ['month', 'all'] : [])]), filter_upstream: some(['up-1', 'up-2', 'up-gone']), filter_operation: some(['chat', 'embeddings']), filter_runtime_location: some(['HKG', 'x']), group_by: () => oneOf(['keyId', 'userId', 'model', 'upstream', 'operation', 'runtimeLocation']), format: () => 'buckets', dimension: () => oneOf(['keyId', 'userId', 'model', 'upstream', 'operation', 'runtimeLocation']), cursor }, { ...always, format: 100, ...rare, bucket: 90, group_by: 80, dimension: 40, cursor: 40 })],
    [6, () => query('/api/upstream-metrics', { upstream_id: () => oneOf(['up-1', 'up-2', 'up-3', 'x', '']), start: () => oneOf([1_767_300_000, 1_767_310_000, '-5', 'x']), end: () => oneOf([1_767_320_000, 1_767_330_000, 0]), step: () => oneOf([60, 3600, 0]) }, { upstream_id: 98, start: 98, end: 98, step: 98 })],
    [22, () => query('/api/request-logs', logs, few)],
    [10, () => query('/api/request-logs/stats', logs, few)],
    [10, () => query('/api/request-logs/export', logs, { ...few, start_ms: 70 })],
    [6, async () => ({ path: `/api/request-logs/${await world.one('SELECT id FROM request_logs', ['x'])}`, as: everyone() })],
    [2, () => ({ method: 'POST', path: '/api/request-logs/cleanup', body: spoiled({ before_ms: oneOf([NOW - 50 * 86_400_000, NOW - 86_400_000, 0]), ...(chance(50) ? { limit: oneOf([1, 5, 5001]) } : {}) }), as: chance(90) ? SESSIONS.admin! : everyone() })],
    [2, () => ({ method: 'PUT', path: '/api/site-settings/request-logs', body: { enabled: true, retention_days: 30, record_ip: true, user_max_range_days: oneOf([1, 90]), user_export_enabled: chance(50) } })],
  ])(),
};
