// What the control plane's zod schemas make of bodies and query strings:
// the shaped value, or the message the API answers with.
//
//   control-schemas.mts [cases per schema=60] [seed=7] [file]

import { writeFileSync } from 'node:fs';
import { join } from 'node:path';
import { pathToFileURL } from 'node:url';

import { chance, oneOf, reseed } from './translate/random.mts';
import { repoRoot } from './translate/setup.mts';
import { mutated, VALUES } from './upstreams/mutate.mts';

const [cases = '60', seed = '7', file = join(repoRoot, 'crates/gateway/control-plane/tests/schemas.generated.json')] = process.argv.slice(2);
const load = (path: string) => import(pathToFileURL(join(process.env.FLOWAY_TS_DIR!, path)).href);
const control = await load('gateway/control-plane/src/schemas.ts');
const upstream = await load('upstreams/core/control-plane/src/schemas.ts');

const model = {
  upstreamModelId: 'gpt-5', publicModelId: 'gpt', kind: 'generation', endpoints: { openaiResponses: {}, openaiChatCompletions: { extra: 1 } },
  display_name: 'GPT', pricing: { entries: [{ rates: { input_tokens: '1.250', output_tokens: '10' } }, { selector: { serviceTier: 'priority' }, rates: { input_tokens: '2' } }] },
  optionOverrides: {}, limits: { max_context_window_tokens: 1000, max_output_tokens: 1.5 },
  generation: {
    modalities: { input: ['text', 'image', 'text'], output: ['text'] }, image_detail_original: false,
    reasoning: { effort: { supported: ['low', 'high', 'low'], default: 'low' }, budget_tokens: { min: 0, max: 100 }, adaptive: true, can_disable: true },
  },
  opaqueBlobCompatibilityScope: { bindToUpstream: true, key: 'k' },
};
const imageModel = { upstreamModelId: 'img', endpoints: { openaiImagesGenerations: {} }, generation: { modalities: { input: ['text'], output: ['image'] } } };
const rerankModel = { upstreamModelId: 'rr', endpoints: { rerank: {} }, rerankTarget: { protocol: 'cohere-v2', path: '/v2/rerank' } };
const decisionModel = { upstreamModelId: 'dd', kind: 'decision', endpoints: { decision: {} }, decisionTarget: { protocol: 'openai-decisions', path: '/v1/systemone' } };
const record = { id: 'u1', kind: 'custom', config: { a: 1 }, state: null, extra: [1], proxy_fallback_list: [{ id: 'p1', colos: ['HKG'] }, { id: 'direct_fetch' }] };
const alias = {
  name: 'fast', kind: 'generation', selection: 'random', display_name: null, visible_in_models_list: true,
  targets: [{ target_model_id: 'gpt-5', rules: { reasoning: { effort: 'low', budget_tokens: 5, adaptive: false, summary: 'auto' }, verbosity: 'low', serviceTier: 'x' } }, { target_model_id: 'b', rules: {} }],
  announced_metadata: { limits: { max_output_tokens: 5 }, generation: model.generation }, sort_order: 3,
};
const settings = {
  randomizeUpstreams: true, openaiResponsesRetentionSeconds: 172800, earlyStreamResponse: { mode: 'per-protocol', protocols: { anthropicMessages: true, openaiResponses: false } },
  streamItemSerialization: 'auto', openaiResponsesPingKeepAlive: false, anthropicMessagesCacheTtl: '5m', codexAutoApprovalModels: ['a.*', 'codex-auto-review'],
};
const key = { name: 'k', enabled: true, upstream_ids: ['a', 'b'], dump_retention_seconds: 3600, client_settings: settings, key_source: 'custom', custom_key: 'abc' };
const user = { username: 'al.ice', password: 'secret', isAdmin: false, enabled: true, groupIds: [1, 2] };
const accessRecord = (scope: object, values: object) => ({ principal: { kind: 'user', id: 2 }, scope, sortOrder: 0, values });
const search = {
  backend: 'jina', tavily: { apiKey: '' }, microsoftWebIq: { apiKey: 'x', y: 1 }, jina: { apiKey: 'j' }, passthroughOpenAiSearch: { enabled: true, upstreamId: 'u', model: 'm' },
};
const usage = { start: '2026-01-01T00', end: '2026-01-02T00', key_id: 'k', include_key_metadata: '1', include_user_metadata: '1', view: 'all-by-user' };
const overview = {
  start: '2026-01-01T00', end: '2026-01-02T00', bucket: 'day', timezone: 'Asia/Shanghai', timezone_offset_minutes: '-480',
  filter_model: 'a', filter_upstream: ['a', '', 'b'], filter_user_id: ['1', '22'], filter_key_id: '', group_by: 'model', cursor: '2026-01-01T00',
};

const control_ = (names: string, ...bases: unknown[]) => names.split(' ').map(name => [name, control[name], bases] as const);
const upstream_ = (name: string, ...bases: unknown[]) => [[name, upstream[name], bases] as const];
const SCHEMAS = [
  ...control_('authLoginBody', { username: 'bob', password: 'x' }, { username: '', password: '' }),
  ...control_('authLoginTwoFactorBody', { challengeToken: 't', code: '123456' }),
  ...control_('passkeyAuthOptionsBody', { username: 'bob' }, {}),
  ...control_('passkeyAuthVerifyBody passkeyRegisterVerifyBody', { challengeKey: 'c', response: { id: 'x' }, name: ' My key ' }),
  ...control_('totpEnableBody totpDisableBody', { code: '123456', password: 'p' }, { password: 'p' }),
  ...control_('createUserBody updateUserBody', user, { username: 'a', password: 'b' }),
  ...control_('createGroupBody updateGroupBody', { name: ' Team ', hue: 12, memberIds: [1, 2, 3] }, { name: 'x', hue: 0 }),
  ...control_('accessRecordBody',
    accessRecord({ kind: 'upstreamModel', upstreamId: 'u', model: { kind: 'regex', value: '^gpt' } }, { 'Model.Use': true }),
    accessRecord({ kind: 'upstreams' }, { 'Model.Use': false, 'Upstream.Edit': 'models' }),
    accessRecord({ kind: 'group', groupId: 3 }, { 'User.ViewStats': true, 'Permission.View': false }),
    accessRecord({ kind: 'self' }, { 'Permission.View': true })),
  ...control_('resolveAccessBody', { principal: { kind: 'group', id: 2 }, scope: { kind: 'user', userId: 3 }, excludeRecordId: 4 }, { principal: { kind: 'user', id: 2 }, scope: { kind: 'upstream', upstreamId: 'u' } }),
  ...control_('reorderAccessRecordsBody', { expectedIds: [1, 2, 3], ids: [3, 1, 2] }),
  ...control_('reorderUpstreamsBody', { expectedIds: ['a', 'b', 'c'], ids: ['c', 'a', 'b'] }, { expectedIds: ['a', 'b'], ids: ['a', 'b'] }),
  ...control_('changeOwnPasswordBody', { currentPassword: 'a', newPassword: 'b' }),
  ...control_('updateOwnPreferencesBody', { quotaDisplay: 'used', language: null, uiTextEditor: true, mergeModelVariants: false, foldSmallSeries: true }, { language: 'en' }),
  ...control_('clientSettingsOverridesBody', settings, { openaiResponsesRetentionSeconds: 0, earlyStreamResponse: { mode: 'all', value: true } }, { openaiResponsesRetentionSeconds: 5 }),
  ...control_('createKeyBody updateKeyBody rotateKeyBody', key, { name: 'x', upstream_ids: null, dump_retention_seconds: null }),
  ...control_('updateUpstreamBody', {
    kind: 'custom', name: 'n', enabled: true, usage_refresh_interval_minutes: 5, option_overrides: {}, disabled_public_model_ids: [' a ', 'a', 'b', ''], proxy_fallback_list: record.proxy_fallback_list,
    model_prefix: { prefix: 'a/b/', addressable: ['prefixed'], listed: ['unprefixed', 'prefixed'] }, hue: 359, config: { baseUrl: 'x' }, manual_models: [model, imageModel, rerankModel],
  }, { sort_order: 1 }, { manual_models: [rerankModel] }, { manual_models: [decisionModel] }, { manual_models: [{ ...model, decisionTarget: decisionModel.decisionTarget }] }, { manual_models: [imageModel] }, { manual_models: [model] }),
  ...control_('createProxyBody updateProxyBody', { name: 'p', url: 'socks5://h:1', dial_timeout_seconds: 5 }, { name: 'p', url: 'u', dial_timeout_seconds: null }),
  ...control_('testProxyBody', { url: 'socks5://h:1', dial_timeout_seconds: 600, anchor: 'aws' }),
  ...control_('resetBackoffBody', { upstream_id: 'u' }),
  ...control_('proxyOptionsQuery', { upstream_id: 'u' }),
  ...control_('upstreamOptionsQuery', { view: 'key' }),
  ...control_('webSearchConfigSchema', search, { ...search, passthroughOpenAiSearch: { enabled: false, upstreamId: '', model: '' } }),
  ...control_('createAliasBody', alias, { ...alias, kind: 'embedding', targets: [{ target_model_id: 'e', rules: {} }], announced_metadata: null }, { ...alias, kind: 'rerank', targets: [{ target_model_id: 'e', rules: {} }] }),
  ...control_('siteSettingsBody', { site_name: ' Name ', announcement: ' hi ' }, { site_name: 'x'.repeat(65) }, { announcement: 'x'.repeat(4001) }, {}),
  ...control_('requestLogSettingsBody', { enabled: true, retention_days: 30, record_ip: false, user_max_range_days: 90, user_export_enabled: true }),
  ...control_('requestLogsCleanupBody', { before_ms: 1700000000000, limit: 5000 }),
  ...control_('importBody', { version: control.EXPORT_VERSION, mode: 'merge', data: { users: [] } }),
  ...upstream_('recordOnlyBody', { record }),
  ...upstream_('oauthAuthorizeUrlBody', { record, challenge: 'c', state: 's' }),
];
// Query strings hold texts, and lists of a parameter given several times.
const QUERIES = [
  ...control_('requestLogsListQuery', { view: 'all', start_ms: '1', end_ms: '2e3', user_id: '3', key_id: 'k', upstream_id: 'u', model: ' m ', operation: 'chat', outcome: 'ok', failures: 'true', q: 'q', before: 'b', page: '2', limit: '200', include_facets: 'false' }),
  ...control_('exportQuery', { include_performance: '1' }),
  ...control_('tokenUsageQuery webSearchUsageQuery', { ...usage, backend: 'jina' }),
  ...control_('modelsQuery', { aliases: 'false', include_unlisted: 'true' }),
  ...control_('tokenUsageOverviewQuery', { ...overview, format: 'fixed-buckets' }, { ...overview, format: 'fixed-buckets', filter_user_id: ['0', '3'] }),
  ...control_('performanceQuery', { ...overview, format: 'buckets', dimension: 'operation', filter_operation: 'chat', filter_runtime_location: ['a', 'b'] }),
  ...control_('upstreamMetricsQuery', { upstream_id: 'u', start: '-5', end: '10', step: '60' }),
];
const LARGE = [...VALUES, 9007199254740993, -9007199254740993, 1e21, 86400, 315446400, 'x'.repeat(70), 'x'.repeat(1025), '(', ['a', 'a'], [1, 1], [2, 1], { mode: 'all' }, { kind: 'users' }, 'generation', 'rerank', 'regex', '__proto__', ['none'], ['image'], 0.1, 'full'];
const TEXTS = [...VALUES.slice(0, 2), '', ' ', '0', '1', '-1', '1.5', '0x10', '1e400', 'NaN', 'abc', ' 7 ', '201', 'true', 'all', 'day', '14d', '0d', '2026-01-01T00:00', ['1', '2'], ['', 'x'], ['0', '01'], 'x'.repeat(201)];

reseed(Number(seed));
const vectors: unknown[] = [];
const run = (name: string, schema: any, value: unknown) => {
  const parsed = schema.safeParse(value);
  vectors.push({ schema: name, value, ...(parsed.success ? { parsed: parsed.data } : { error: parsed.error.issues[0].message }) });
};
for (const [schemas, values] of [[SCHEMAS, LARGE], [QUERIES, TEXTS]] as const) {
  for (const [name, schema, bases] of schemas) {
    if (schema === undefined) throw new Error(`no schema ${name}`);
    for (const base of bases) run(name, schema, base);
    for (let index = 0; index < Number(cases); index += 1) {
      let value = mutated(oneOf([...bases]), values);
      while (chance(30)) value = mutated(value, values);
      if (chance(10) && value !== null && typeof value === 'object' && !Array.isArray(value)) value = { ...value, unknown_a: 1, unknown_b: 2 };
      run(name, schema, value);
    }
    if (schemas === SCHEMAS) for (const value of [[], 'x', null, 5]) run(name, schema, value);
  }
}
writeFileSync(file, `${JSON.stringify(vectors, null, file.includes('generated') ? 1 : undefined)}\n`);
console.log(vectors.length, 'vectors');
