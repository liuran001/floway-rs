// Scenarios for recorded usage, performance telemetry, their monitoring
// aggregations and request logs. Part of repo-scenarios.mts.

import type { Scenario, Step } from './repo-scenarios.mts';

const START = Date.UTC(2026, 0, 2, 3, 4, 5, 678);

// A deterministic stream in [0, n), so the bulk rows below vary.
let seed = 20_260_102;
const pick = (n: number) => {
  seed = (Math.imul(seed, 1_103_515_245) + 12_345) >>> 0;
  return Math.floor((seed / 2 ** 32) * n);
};
const oneOf = <T,>(values: readonly T[]): T => values[pick(values.length)]!;

// Two users own keys; `ghost` has rows but no key.
const KEYS = ['k1', 'k2', 'k2b', 'k3', 'ghost', 'k10'];
const MODELS = ['gpt', 'Claude', 'claude-2', '\u00e9mile'];
const HOURS = ['2025-12-31T22', '2025-12-31T23', '2026-01-01T00', '2026-01-01T05', '2026-01-01T06', '2026-01-02T03', '2026-02-01T00'];
const keyRows = [['k1', 1], ['k2', 2], ['k2b', 2], ['k3', 3], ['k10', 10]].map(([id, owner], at) =>
  `INSERT INTO api_keys (id, user_id, name, key, created_at, server_secret) VALUES ('${id}', ${owner}, '${id}', 'sk-${id}', '2026', '${String(at + 1).padStart(2, '0').repeat(32)}')`);

const usage = (over: Record<string, unknown> = {}) => ({
  keyId: 'k1',
  model: 'gpt',
  upstream: 'u1',
  hour: '2026-01-02T03',
  pricingSelector: {},
  requests: 1,
  metrics: [{ metric: 'input_tokens', quantity: '10', unitPrice: '0.00000125' }],
  ...over,
});
const metric = (name: string, quantity: string, unitPrice: string | null = null) => ({ metric: name, quantity, unitPrice });

const usageRows: Step[] = [];
const coordinates = new Set<string>();
while (usageRows.length < 60) {
  const record = usage({
    keyId: oneOf(KEYS),
    model: oneOf(MODELS),
    upstream: oneOf(['u1', 'u2', null]),
    hour: oneOf(HOURS),
    pricingSelector: oneOf([{}, { serviceTier: 'flex' }]),
    requests: 1 + pick(9),
    metrics: [
      metric('output_tokens', String(pick(5000)), oneOf(['0.00001', '0.000015', null])),
      metric('input_tokens', oneOf(['7', String(pick(100_000))]), oneOf(['0.00000125', '0.000003'])),
      ...(pick(3) === 0 ? [metric('input_audio_seconds', `${pick(60)}.${1 + pick(9)}`, '0.0001')] : []),
    ],
  });
  const key = JSON.stringify([record.keyId, record.model, record.upstream, record.hour, record.pricingSelector]);
  if (coordinates.has(key)) continue;
  coordinates.add(key);
  usageRows.push({ call: 'usage.set', args: [record] });
}
// The earliest hour belongs to the last key and user in facet order.
usageRows.push({ call: 'usage.set', args: [usage({ keyId: 'k3', hour: '2025-12-31T21' })] });

const usageOverview = (over: Record<string, unknown> = {}, filters: Record<string, unknown> = {}): Step => ({
  call: 'usage.queryOverview',
  args: [{
    actorUserId: 2,
    isAdmin: true,
    visibleUserIds: [],
    visibleUpstreams: [],
    start: '2025-12-31T00',
    end: '2026-03-01T00',
    ownedKeysOnly: false,
    filters: { keyIds: [], userIds: [], models: [], upstreams: [], ...filters },
    bucket: 'all',
    hourlyBuckets: [],
    ...over,
  }],
});

const performanceSample = (over: Record<string, unknown> = {}) => ({
  hour: '2026-01-02T03',
  keyId: 'k1',
  model: 'gpt',
  upstream: 'u1',
  operation: 'chat',
  runtimeLocation: 'HKG',
  ttftMs: 250,
  success: true,
  ...over,
});
const dimensions = (over: Record<string, unknown> = {}) => {
  const { ttftMs: _ttft, success: _success, ...rest } = performanceSample(over);
  return rest;
};
const randomDimensions = () => ({
  hour: oneOf(HOURS),
  keyId: oneOf(KEYS),
  model: oneOf(MODELS),
  upstream: oneOf(['u1', 'u2']),
  operation: oneOf(['chat', 'chat', 'embeddings']),
  runtimeLocation: oneOf(['HKG', 'unknown']),
});
const performanceRows: Step[] = Array.from({ length: 120 }, () => {
  const kind = pick(10);
  if (kind === 0) return { call: 'performance.recordZeroOutputError', args: [randomDimensions()] };
  if (kind === 1) return { call: 'performance.recordNeutral', args: [randomDimensions()] };
  return {
    call: 'performance.recordSample',
    args: [{
      ...randomDimensions(),
      ttftMs: oneOf([pick(400), pick(4000), pick(400_000)]),
      ...(pick(4) === 0 ? {} : { tpotUs: oneOf([pick(3000), pick(60_000), pick(20_000_000)]) }),
      success: pick(6) !== 0,
    }],
  };
});

const performanceFilters = (over: Record<string, unknown>) => ({ keyIds: [], userIds: [], models: [], upstreams: [], operations: [], runtimeLocations: [], ...over });
const performanceBase = {
  actorUserId: 2,
  isAdmin: true,
  visibleUserIds: [],
  visibleUpstreams: [],
  start: '2025-12-31T00',
  end: '2026-03-01T00',
};
const performanceOverview = (over: Record<string, unknown> = {}, filters: Record<string, unknown> = {}): Step => ({
  call: '$performanceOverview',
  args: [{ ...performanceBase, groupBy: 'model', filters: performanceFilters(filters), bucketPrefix: 10, ...over }],
});
const performanceSlices = (over: Record<string, unknown> = {}, filters: Record<string, unknown> = {}): Step => ({
  call: 'performance.querySlices',
  args: [{
    ...performanceBase,
    dimension: 'model',
    filters: performanceFilters(filters),
    ownedKeysOnly: false,
    bucket: 'all',
    hourlyBuckets: [],
    includeTotals: true,
    includeFacets: true,
    ...over,
  }],
});

const BUCKETS = [
  { bucket: { origin: '2025-12-31T00', hours: 1 } },
  { bucket: { origin: '2025-12-31T17', hours: 6 } },
  { bucket: { origin: '2025-12-31T00', hours: 24 }, hourlyBuckets: [1] },
  { bucket: { calendar: 'month', timezoneOffsetMinutes: 0 }, hourlyBuckets: ['2025-12', '2026-02'] },
  { bucket: { calendar: 'month', timezoneOffsetMinutes: -480 } },
  { bucket: { calendar: 'year', timezoneOffsetMinutes: 90 } },
];
const VISIBILITIES = [
  { isAdmin: false },
  { isAdmin: false, visibleUserIds: [2] },
  { isAdmin: false, visibleUserIds: [0, 3] },
  { isAdmin: false, visibleUpstreams: ['u2'] },
  { isAdmin: false, visibleUserIds: [2], visibleUpstreams: ['u1'], start: '2026-01-01T00', end: '2026-01-02T03' },
];

const log = (id: string, over: Record<string, unknown> = {}) => ({
  id,
  startedAt: START - 1000,
  createdAt: START,
  userId: 1,
  keyId: 'k1',
  upstreamId: 'u1',
  method: 'POST',
  path: '/v1/chat/completions',
  operation: 'chat',
  requestedModel: 'gpt',
  model: 'gpt-5',
  targetApi: 'openaiResponses',
  isStream: true,
  status: 200,
  outcome: 'ok',
  durationMs: 1000,
  ttftMs: 120,
  tpotUs: 8000,
  inputTokens: 100,
  outputTokens: 20,
  cacheReadTokens: 5,
  cacheWriteTokens: 3,
  cacheWrite1hTokens: 2,
  costNanodollars: 1_500_000_000,
  costUsd: '1.5',
  usageDetail: null,
  errorSummary: null,
  adminMeta: null,
  hasDump: false,
  ...over,
});
const list = (filter: Record<string, unknown> = {}, over: Record<string, unknown> = {}): Step =>
  ({ call: 'requestLogs.list', args: [{ filter: { allowedUserIds: null, ...filter }, limit: 50, ...over }] });
const stats = (filter: Record<string, unknown> = {}, ...now: number[]): Step =>
  ({ call: 'requestLogs.stats', args: [{ allowedUserIds: null, ...filter }, ...now] });
const FILTERS = [
  {},
  { allowedUserIds: [] },
  { allowedUserIds: [2] },
  { allowedUserIds: [2, 3] },
  { startMs: START + 1, endMs: START + 3 },
  { userId: 2 },
  { keyId: 'k2' },
  { upstreamId: 'u2' },
  { model: 'GPT' },
  { model: '' },
  { model: '5 g' },
  { operation: 'embeddings' },
  { outcome: 'aborted' },
  { failuresOnly: true },
  { failuresOnly: false },
  { q: '' },
  { q: 'BOB' },
  { q: 'k1' },
  { q: '429' },
  { q: 'rate limited' },
  { q: 'Upper' },
  { q: 'Upper', includeUpstreamInSearch: true },
  { q: '10.0.0.' },
  { q: '10.0.0.', includeAdminMetaInSearch: true },
  { q: 'REQ-9', includeAdminMetaInSearch: true, includeUpstreamInSearch: true, userId: 2, failuresOnly: true },
];

export const monitoringScenarios: Scenario[] = [
  {
    name: 'usage: record adds, set replaces',
    steps: [
      { call: 'usage.record', args: [usage()] },
      { call: 'usage.record', args: [usage({ requests: 2, metrics: [metric('input_tokens', '32', '0.5'), metric('output_tokens', '1.25')] })] },
      { call: 'usage.record', args: [usage({ upstream: null, metrics: [] })] },
      { call: 'usage.record', args: [usage({ upstream: '', requests: 4 })] },
      { call: 'usage.record', args: [usage({ pricingSelector: { serviceTier: 'flex', inputTokens: { value: 200_000, operator: 'gt' } } })] },
      { call: 'usage.listAll' },
      // Decimal quantities, and integers whose sum leaves 64 bits.
      { call: 'usage.record', args: [usage({ metrics: [metric('output_tokens', '0.75'), metric('input_tokens', '0.5')] })] },
      { call: 'usage.record', args: [usage({ hour: '2026-01-02T04', metrics: [metric('input_tokens', '9223372036854775806')] })] },
      { call: 'usage.record', args: [usage({ hour: '2026-01-02T04', metrics: [metric('input_tokens', '1')] })] },
      { call: 'usage.record', args: [usage({ hour: '2026-01-02T04', metrics: [metric('input_tokens', '1')] })] },
      { call: 'usage.record', args: [usage({ hour: '2026-01-02T04', metrics: [metric('input_tokens', '9223372036854775809')] })] },
      { call: 'usage.listAll' },
      // The request counts even when its metrics are rejected.
      { call: 'usage.record', args: [usage({ hour: '2026-01-02T05', metrics: [metric('input_tokens', '1'), metric('input_tokens', '2')] })] },
      { call: 'usage.record', args: [usage({ hour: '2026-01-02T05', metrics: [metric('input_tokens', '01')] })] },
      { call: 'usage.record', args: [usage({ hour: '2026-01-02T05', metrics: [metric('input_tokens', '1', '1.50')] })] },
      { call: 'usage.record', args: [usage({ hour: '2026-01-02T05', metrics: [metric('input_tokens', '-1')] })] },
      { call: 'usage.set', args: [usage({ hour: '2026-01-02T06', metrics: [metric('input_tokens', '01')] })] },
      // One stored quantity that cannot be added loses only itself.
      { call: '$sql', args: ["UPDATE usage SET quantity = 'x' WHERE hour = '2026-01-02T04'"] },
      { call: 'usage.record', args: [usage({ hour: '2026-01-02T04', metrics: [metric('input_tokens', '1'), metric('output_tokens', '2')] })] },
      { call: 'usage.record', args: [usage({ hour: '2026-01-02T04', metrics: [metric('input_tokens', '1'), metric('output_tokens', '0.5')] })] },
      { call: 'usage.listAll' },
      { call: '$sql', args: ["DELETE FROM usage WHERE quantity = 'x'"] },
      { call: 'usage.query', args: [{ start: '2026-01-02T03', end: '2026-01-02T05' }] },
      { call: 'usage.query', args: [{ start: '2026-01-02T04', end: '2026-01-03T00', keyIds: ['k1', 'k1', 'nope'] }] },
      { call: 'usage.query', args: [{ start: '2026-01-02T03', end: '2026-01-03T00', keyIds: [] }] },
      { call: 'usage.set', args: [usage({ requests: 9, metrics: [metric('rerank_searches', '3', '0.001')] })] },
      { call: 'usage.set', args: [usage({ upstream: '', requests: 0, metrics: [] })] },
      { call: 'usage.set', args: [usage({ upstream: null, requests: 7, hour: '2026-01-01T00' })] },
      { call: 'usage.listAll' },
      { call: '$sql', args: ["UPDATE usage SET unit_price = '1.0' WHERE metric = 'rerank_searches'"] },
      { call: 'usage.listAll' },
      { call: '$sql', args: ["UPDATE usage SET unit_price = NULL, quantity = '3.0' WHERE metric = 'rerank_searches'"] },
      { call: 'usage.listAll' },
      { call: '$sql', args: ["UPDATE usage SET quantity = '3', metric = 'vibes' WHERE metric = 'rerank_searches'"] },
      { call: 'usage.listAll' },
      { call: '$sql', args: ["DELETE FROM usage WHERE metric = 'vibes'"] },
      { call: '$sql', args: ["UPDATE usage SET pricing_selector = '{\"region\":1}'"] },
      { call: 'usage.listAll' },
      { call: 'usage.deleteAll' },
      { call: 'usage.listAll' },
      { call: 'usage.record', args: [usage()] },
    ],
  },
  {
    name: 'usage: overview',
    setup: keyRows,
    steps: [
      ...usageRows,
      usageOverview(),
      ...BUCKETS.map(bucket => usageOverview(bucket)),
      ...VISIBILITIES.map(visibility => usageOverview(visibility)),
      usageOverview({ actorUserId: 1, ownedKeysOnly: true }),
      usageOverview({ ownedKeysOnly: true, isAdmin: false, visibleUserIds: [2], ...BUCKETS[2] }),
      usageOverview({}, { models: ['gpt', 'claude-2'] }),
      usageOverview({}, { upstreams: ['none'] }),
      usageOverview({}, { upstreams: ['upstream:u1', 'u2'] }),
      usageOverview({}, { userIds: [0, 3] }),
      usageOverview({}, { keyIds: ['k2b'] }),
      usageOverview({}, { keyIds: ['nope'], models: ['gpt'] }),
      usageOverview({ start: '2026-02-01T01' }),
      usageOverview({ start: '2026-01-01T00', end: '2026-01-01T05' }),
      usageOverview({ bucket: { origin: '2025-13-01T00', hours: 1 } }),
      usageOverview({ bucket: { origin: '2025-12-01', hours: 1 } }),
      // More than one 64-term chunk per metric.
      ...Array.from({ length: 70 }, (_, at): Step => ({ call: 'usage.set', args: [usage({ model: `m${at % 7}`, keyId: at % 2 ? 'k1' : 'k2', hour: `2026-01-03T${String(at % 24).padStart(2, '0')}`, pricingSelector: at % 3 ? {} : { serviceTier: 'flex' }, metrics: [metric('input_tokens', `${at}.5`, `0.0${at + 1}1`)] })] })),
      usageOverview({ start: '2026-01-03T00', end: '2026-01-04T00' }),
      { call: '$sql', args: ["UPDATE usage_requests SET requests = 9007199254740991 WHERE hour = '2026-01-02T03' AND key_id = 'k1'"] },
      usageOverview({ start: '2026-01-02T00', end: '2026-01-03T00' }),
      { call: '$sql', args: ["UPDATE usage_requests SET requests = -5000 WHERE hour = '2026-01-02T03'"] },
      usageOverview({ start: '2026-01-02T00', end: '2026-01-03T00' }),
      { call: '$sql', args: ["UPDATE usage SET quantity = '1.0' WHERE hour = '2026-02-01T00' AND metric = 'input_tokens'"] },
      usageOverview({ start: '2026-02-01T00' }),
      // Validation covers what the filters leave out.
      usageOverview({ start: '2026-02-01T00' }, { models: ['nope'] }),
      { call: '$sql', args: ["UPDATE usage SET quantity = '1', metric = 'vibes' WHERE hour = '2026-02-01T00' AND metric = 'input_tokens'"] },
      usageOverview({ start: '2026-02-01T00' }),
    ],
  },
  {
    name: 'webSearchUsage',
    steps: [
      { call: 'webSearchUsage.record', args: [{ backend: 'tavily', keyId: 'k1', action: 'search', hour: '2026-01-02T03', requests: 2 }] },
      { call: 'webSearchUsage.record', args: [{ backend: 'tavily', keyId: 'k1', action: 'search', hour: '2026-01-02T03', requests: 3 }] },
      { call: 'webSearchUsage.record', args: [{ backend: 'jina', keyId: 'k1', action: 'fetch_page', hour: '2026-01-02T02', requests: 1 }] },
      { call: 'webSearchUsage.record', args: [{ backend: 'microsoft-web-iq', keyId: 'k2', action: 'search', hour: '2026-01-02T04', requests: 1 }] },
      { call: 'webSearchUsage.set', args: [{ backend: 'jina', keyId: 'k2', action: 'search', hour: '2026-01-02T03', requests: 7 }] },
      { call: 'webSearchUsage.listAll' },
      { call: 'webSearchUsage.set', args: [{ backend: 'tavily', keyId: 'k1', action: 'search', hour: '2026-01-02T03', requests: 1 }] },
      ...[
        {}, { backend: 'jina' }, { keyId: 'k1' }, { keyId: '' }, { action: 'search' },
        { backend: 'jina', keyId: 'k2', action: 'search' }, { backend: 'tavily', action: 'fetch_page' },
        { start: '2026-01-02T03', end: '2026-01-02T04' },
      ].map(over => ({ call: 'webSearchUsage.query', args: [{ start: '2026-01-01T00', end: '2026-02-01T00', ...over }] })),
      { call: 'webSearchUsage.deleteAll' },
      { call: 'webSearchUsage.listAll' },
      { call: 'webSearchUsage.record', args: [{ backend: 'jina', keyId: 'k1', action: 'fetch_page', hour: '2026-01-02T02', requests: 1 }] },
    ],
  },
  {
    name: 'performance: samples and records',
    steps: [
      ...[0, 0.5, 100, 100.2, 101, 300_000, 300_001].map(ttftMs => ({ call: 'performance.recordSample', args: [performanceSample({ ttftMs })] })),
      ...[0, 500, 500.5, 10_000_000, 10_000_001].map(tpotUs => ({ call: 'performance.recordSample', args: [performanceSample({ ttftMs: 10, tpotUs, success: false })] })),
      { call: 'performance.recordSample', args: [performanceSample({ ttftMs: -1 })] },
      { call: 'performance.recordSample', args: [performanceSample({ tpotUs: -0.5 })] },
      { call: 'performance.recordZeroOutputError', args: [dimensions()] },
      { call: 'performance.recordZeroOutputError', args: [dimensions({ hour: '2026-01-02T02' })] },
      { call: 'performance.recordNeutral', args: [dimensions()] },
      { call: 'performance.recordNeutral', args: [dimensions({ operation: 'rerank', runtimeLocation: 'unknown' })] },
      { call: 'performance.listAll' },
      { call: 'performance.set', args: [{ ...dimensions(), requests: 5, ttftSamplesOk: 1, errorsWithOutput: 1, errorsNoOutput: 1, neutral: 2, tpotSamples: 1, ttftMsSum: 12.5, tpotUsSum: 9, buckets: [{ metric: 'tpot_us', lower: 0, upper: 500, count: 1 }, { metric: 'ttft_ms', lower: 300_000, upper: null, count: 2 }] }] },
      { call: 'performance.set', args: [{ ...dimensions({ keyId: 'k2', operation: 'image_edit' }), requests: 1, ttftSamplesOk: 0, errorsWithOutput: 0, errorsNoOutput: 0, neutral: 1, tpotSamples: 0, ttftMsSum: 0, tpotUsSum: 0, buckets: [] }] },
      { call: 'performance.listAll' },
      { call: '$sql', args: ["DELETE FROM performance_summary WHERE key_id = 'k1'"] },
      { call: 'performance.listAll' },
      { call: '$sql', args: ["UPDATE performance_summary SET operation = 'sing'"] },
      { call: 'performance.listAll' },
      { call: 'performance.deleteAll' },
      { call: 'performance.listAll' },
      { call: 'performance.recordSample', args: [performanceSample({ tpotUs: 7.25 })] },
    ],
  },
  {
    name: 'performance: overview and slices',
    setup: keyRows,
    steps: [
      ...performanceRows,
      performanceOverview(),
      ...['keyId', 'userId', 'upstream', 'operation', 'runtimeLocation'].map((groupBy, at) => performanceOverview({ groupBy, bucketPrefix: [13, 7, 4, 10, 0][at] })),
      performanceOverview({ groupBy: 'keyId', actorUserId: 1, isAdmin: false }),
      ...VISIBILITIES.map(visibility => performanceOverview(visibility)),
      ...[
        { models: ['gpt', 'nope'] }, { upstreams: ['u1'] }, { operations: ['embeddings'] },
        { runtimeLocations: ['HKG'] }, { userIds: [2, 3] }, { keyIds: ['ghost', 'k1'] },
      ].flatMap(filters => [performanceOverview({}, filters), performanceSlices({}, filters)]),
      performanceOverview({ start: '2026-02-01T01' }),
      performanceSlices(),
      ...BUCKETS.map((bucket, at) => performanceSlices({ ...bucket, dimension: ['model', 'keyId', 'userId', 'upstream', 'operation', 'runtimeLocation'][at] })),
      ...VISIBILITIES.map(visibility => performanceSlices({ ...visibility, dimension: 'userId' })),
      performanceSlices({ ownedKeysOnly: true, dimension: 'keyId' }),
      performanceSlices({ dimension: 'none' }),
      performanceSlices({ dimension: 'none', includeTotals: false }),
      performanceSlices({ includeTotals: false }),
      performanceSlices({ includeFacets: false }),
      performanceSlices({ start: '2026-02-01T01' }),
      performanceSlices({ bucket: { origin: 'x', hours: 1 } }),
      { call: '$sql', args: ["UPDATE performance_summary SET requests = 9007199254740991 WHERE rowid = 1"] },
      performanceOverview(),
      performanceSlices(),
      { call: '$sql', args: ['UPDATE performance_summary SET requests = 1 WHERE rowid = 1'] },
      { call: '$sql', args: ["INSERT INTO performance_buckets SELECT hour, key_id, model, upstream, operation, runtime_location, 'ttft_ms', 100, 201, 1 FROM performance_summary WHERE rowid NOT IN (SELECT s.rowid FROM performance_summary s JOIN performance_buckets b USING (hour, key_id, model, upstream, operation, runtime_location) WHERE b.metric = 'ttft_ms' AND b.lower = 100) LIMIT 1"] },
      performanceOverview(),
      performanceSlices(),
      { call: '$sql', args: ['DELETE FROM performance_buckets WHERE upper = 201'] },
      { call: '$sql', args: ["UPDATE performance_summary SET operation = 'sing' WHERE hour = '2026-02-01T00'"] },
      performanceOverview(),
      performanceSlices(),
      performanceSlices({ end: '2026-02-01T00' }),
      { call: '$sql', args: ["UPDATE performance_buckets SET operation = 'sing' WHERE hour = '2026-02-01T00'"] },
      performanceOverview(),
      performanceSlices(),
      performanceSlices({ includeFacets: false }),
      { call: '$sql', args: ["DELETE FROM performance_summary WHERE hour = '2026-02-01T00'"] },
      performanceOverview(),
      performanceOverview({ groupBy: 'keyId' }),
    ],
  },
  {
    name: 'requestLogs: insert, list, detail, stats',
    setup: [
      ...keyRows,
      "UPDATE api_keys SET deleted_at = '2026' WHERE id = 'k3'",
      "UPDATE api_keys SET dump_retention_seconds = 60 WHERE id IN ('k1', 'k3')",
      "INSERT INTO users (id, username, created_at) VALUES (2, 'Bob', 'x')",
      "INSERT INTO upstreams (id, kind, name, created_at, updated_at, config_json, hue) VALUES ('u1', 'openai', 'Upper', 'x', 'x', '{}', 12), ('u2', 'azure', 'Other', 'x', 'x', '{}', 0)",
      "INSERT INTO dump_records (key_id, id, created_at, meta_json, request_headers_json) VALUES ('k1', 'l1', 0, '{}', '[]'), ('k1', 'l2', 0, '{}', '[]'), ('k2', 'l3', 0, '{}', '[]'), ('k3', 'l5', 0, '{}', '[]'), ('k1', 'l7', 0, '{}', '[]')",
    ],
    steps: [
      { call: 'requestLogs.insert', args: [log('l1', { hasDump: true, usageDetail: { pricingSelector: { serviceTier: 'flex' }, serviceTier: null, metrics: [{ metric: 'input_tokens', quantity: '1', unitPrice: null, cost: null }] } })] },
      { call: 'requestLogs.insert', args: [log('l2', { createdAt: START + 1, model: null, ttftMs: 99.5, tpotUs: null, costNanodollars: null, costUsd: null })] },
      { call: 'requestLogs.insert', args: [log('l3', { createdAt: START + 1, userId: 2, keyId: 'k2', upstreamId: 'u2', hasDump: true, status: 429, outcome: 'upstream_error', errorSummary: 'Rate limited', adminMeta: { clientIp: '10.0.0.1', upstreamRequestId: 'req-9', failoverAttempts: [{ upstreamId: 'u1', status: 500 }] }, costNanodollars: 1 })] },
      { call: 'requestLogs.insert', args: [log('l4', { createdAt: START + 2, userId: 2, keyId: 'k2b', upstreamId: 'gone', isStream: false, targetApi: null, status: null, outcome: 'aborted' })] },
      { call: 'requestLogs.insert', args: [log('l5', { createdAt: START + 3, userId: 3, keyId: 'k3', hasDump: true, operation: 'embeddings', requestedModel: null, model: 'emb' })] },
      { call: 'requestLogs.insert', args: [log('l6', { createdAt: START + 4, userId: 9, keyId: 'nope', upstreamId: null, outcome: 'failed' })] },
      { call: 'requestLogs.insert', args: [log('l7', { createdAt: START - 60_000, hasDump: true })] },
      { call: 'requestLogs.insert', args: [log('l1')] },
      ...FILTERS.flatMap(filter => [list(filter), stats(filter)]),
      list({}, { limit: 2 }),
      list({}, { limit: 2, before: 'l4' }),
      list({}, { limit: 2, before: 'l3', offset: 1 }),
      list({}, { limit: 2, before: 'nope' }),
      list({ userId: 2 }, { limit: 1, before: 'l4' }),
      list({}, { limit: 2, offset: 4 }),
      list({}, { limit: 2, offset: -1 }),
      list({}, { limit: 7 }),
      list({}, { limit: 0 }),
      list({}, { includeUsageDetail: true, nowMs: START + 60_001 }),
      { call: 'requestLogs.getById', args: ['l1'] },
      { call: 'requestLogs.getById', args: ['l1', START + 60_000] },
      { call: 'requestLogs.getById', args: ['l1', START + 60_001] },
      { call: 'requestLogs.getById', args: ['nope'] },
      stats({}, START + 60_001),
      stats({ startMs: START + 2 }, START + 60_002),
      { call: '$sql', args: ["UPDATE request_logs SET admin_meta_json = '', usage_detail_json = '{\"b\":1.0,\"1\":2}' WHERE id = 'l1'"] },
      { call: '$sql', args: ["UPDATE upstreams SET kind = 'Not A Kind' WHERE id = 'u1'"] },
      { call: 'requestLogs.getById', args: ['l1'] },
      { call: '$sql', args: ["UPDATE upstreams SET kind = 'openai' WHERE id = 'u1'"] },
      { call: 'requestLogs.getById', args: ['l1'] },
      { call: 'requestLogs.countBefore', args: [START + 1] },
      { call: 'requestLogs.deleteBeforeBatch', args: [START + 3, 3] },
      list(),
      { call: 'requestLogs.deleteBeforeBatch', args: [START + 3, 3] },
      { call: 'requestLogs.deleteBeforeBatch', args: [START + 3, 3] },
      { call: 'requestLogs.countBefore', args: [START + 3] },
      { call: 'requestLogs.insert', args: [log('last')] },
    ],
  },
  {
    // Totals over 50 000 rows or more are kept for 30 s, whatever changes
    // behind the repository's back.
    name: 'requestLogs: cached totals',
    setup: [
      `INSERT INTO request_logs (id, started_at, created_at, user_id, key_id, method, path, operation, outcome, input_tokens)
       WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM n WHERE i < 50000)
       SELECT 'r' || i, 0, i, 1 + (i > 0), 'k', 'GET', '/', 'chat', 'ok', 1 FROM n`,
    ],
    steps: [
      stats({}, START),
      stats({ startMs: 1 }, START),
      stats({ endMs: 49_998 }, START),
      { call: '$sql', args: ['DELETE FROM request_logs WHERE created_at >= 10'] },
      stats({}, START + 29_999),
      stats({ startMs: 0 }, START),
      stats({ endMs: 49_998 }, START),
      stats({ failuresOnly: true }, START),
      stats({}, START + 30_000),
      { call: '$sql', args: ['UPDATE request_logs SET created_at = created_at'] },
      { call: 'requestLogs.deleteBeforeBatch', args: [0, 10] },
      stats({}, START),
      { call: 'requestLogs.deleteBeforeBatch', args: [5, 10] },
      stats({}, START),
    ],
  },
  {
    name: 'requestLogs: deleteAll drops cached totals',
    setup: [
      `INSERT INTO request_logs (id, started_at, created_at, user_id, key_id, method, path, operation, outcome)
       WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM n WHERE i < 49999)
       SELECT 'r' || i, 0, i, 1, 'k', 'GET', '/', 'chat', 'ok' FROM n`,
    ],
    steps: [
      stats({ startMs: 29_999 * 0 }, START),
      { call: 'requestLogs.deleteAll' },
      stats({ startMs: 0 }, START),
    ],
  },
];
